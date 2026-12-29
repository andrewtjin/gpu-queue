//! The queue as it is on disk. Every change is made under one lock and replaces the state
//! file whole, so a power cut leaves either the old queue or the new one.

use crate::Result;
use crate::devices::Devices;
use crate::system::{self, secret};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DIR_VARIABLE: &str = "GPU_QUEUE_DIR";
const FINISHED_JOBS_KEPT: usize = 100;
const CLAIM: &str = "runner.lock";

pub type Environment = BTreeMap<String, String>;

pub struct Request {
    pub name: String,
    pub mins: u64,
    pub gpus: usize,
    pub max_used_mib: Option<u64>,
    pub command: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    pub pause: Option<Pause>,
    /// For whoever looks into a fault by hand. It outlives a runner that is killed.
    pub runner_pid: Option<u32>,
    last_id: u64,
    /// Waiting jobs run in this order.
    pub jobs: Vec<Job>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Pause {
    Freeze,
    Stop,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub mins: u64,
    pub gpus: usize,
    /// Replaces the registered limit of whichever GPU the job gets.
    pub max_used_mib: Option<u64>,
    pub command: Vec<String>,
    pub dir: PathBuf,
    /// The Claude session that queued the job, if one did.
    pub session: Option<String>,
    /// Unique text in the environment of everything the job starts.
    pub marker: String,
    pub starts: u32,
    pub interruptions: u32,
    pub phase: Phase,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Waiting,
    Running {
        since: u64,
        frozen_at: Option<u64>,
        cancel: bool,
        /// The ids of the GPUs it has.
        gpus: Vec<String>,
    },
    Finished {
        code: i32,
    },
}

impl State {
    pub fn job(&mut self, id: u64) -> Result<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|job| job.id == id)
            .ok_or_else(|| format!("there is no job {id}").into())
    }

    /// The running jobs, then the waiting ones in the order they will start.
    pub fn unfinished(&self) -> Vec<&Job> {
        let mut jobs: Vec<&Job> = self.jobs.iter().filter(|job| !job.is_finished()).collect();
        jobs.sort_by_key(|job| job.phase == Phase::Waiting);
        jobs
    }

    pub fn taken_gpus(&self) -> Vec<String> {
        self.jobs
            .iter()
            .filter_map(|job| match &job.phase {
                Phase::Running { gpus, .. } => Some(gpus.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// A job that needs more GPUs than are `registered` does not hold up the others.
    pub fn next_waiting(&mut self, registered: usize) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|job| job.phase == Phase::Waiting && job.gpus <= registered)
    }

    pub fn move_to_front(&mut self, id: u64) -> Result<()> {
        if self.job(id)?.phase != Phase::Waiting {
            return Err(format!("job {id} is not waiting").into());
        }
        self.jobs.sort_by_key(|job| job.id != id);
        Ok(())
    }
}

impl Job {
    pub fn is_finished(&self) -> bool {
        matches!(self.phase, Phase::Finished { .. })
    }
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Store> {
        let dir = match std::env::var_os(DIR_VARIABLE) {
            Some(dir) => std::path::absolute(dir)?,
            None => system::state_folder()?.join("gpu-queue"),
        };
        system::create_private_folder(&dir).map_err(|e| format!("cannot use {}: {e}", dir.display()))?;
        Ok(Store { dir })
    }

    pub fn read(&self) -> Result<State> {
        let _guard = self.lock()?;
        self.load()
    }

    /// Saves what `change` did unless it fails.
    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let _guard = self.lock()?;
        let mut state = self.load()?;
        let result = change(&mut state)?;
        self.replace("state", &state)?;
        Ok(result)
    }

    pub fn register(&self, devices: &Devices) -> Result<()> {
        let _guard = self.lock()?;
        self.replace("devices", devices)
    }

    pub fn devices(&self) -> Result<Devices> {
        match fs::read(self.dir.join("devices.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).map_err(|e| format!("run gpu setup again: {e}"))?),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err("no GPU is registered on this computer yet; run gpu setup".into())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn replace(&self, name: &str, content: &impl Serialize) -> Result<()> {
        let new = self.dir.join(format!("{name}.new"));
        let mut file = File::create(&new).map_err(|e| cannot_write(&new, &e))?;
        file.write_all(&serde_json::to_vec_pretty(content)?)?;
        file.sync_all()?;
        drop(file);
        Ok(fs::rename(new, self.dir.join(format!("{name}.json")))?)
    }

    pub fn submit(&self, request: Request) -> Result<u64> {
        let mut environment = Environment::new();
        for (name, value) in std::env::vars_os() {
            let (Ok(name), Ok(value)) = (name.clone().into_string(), value.into_string()) else {
                return Err(format!("environment variable {name:?} is not valid Unicode").into());
            };
            environment.insert(name, value);
        }
        #[cfg(target_os = "linux")]
        system::note_umask_and_limits(&mut environment);
        let environment = serde_json::to_vec(&environment)?;
        let dir = std::env::current_dir()?;
        self.update(|state| {
            state.last_id += 1;
            let id = state.last_id;
            // It can hold tokens.
            let path = self.environment_path(id);
            secret::save(&path, &environment).map_err(|e| cannot_write(&path, &e))?;
            File::create(self.log_path(id))?;
            state.jobs.push(Job {
                id,
                name: request.name,
                mins: request.mins,
                gpus: request.gpus,
                max_used_mib: request.max_used_mib,
                command: request.command,
                dir,
                session: session(),
                marker: format!("{id}-{}-{}.", nanos(), std::process::id()),
                starts: 0,
                interruptions: 0,
                phase: Phase::Waiting,
            });
            Ok(id)
        })
    }

    pub fn environment(&self, id: u64) -> std::io::Result<Environment> {
        Ok(serde_json::from_slice(&secret::load(&self.environment_path(id))?)?)
    }

    /// Ends a job. `note` goes to its log, where whoever follows it will see it.
    pub fn finish(&self, id: u64, code: i32, note: Option<&str>) -> Result<()> {
        if let Some(note) = note {
            self.note(id, note);
        }
        let dropped = self.update(|state| {
            state.job(id)?.phase = Phase::Finished { code };
            // Finished jobs stay in the order they ended, so the oldest are dropped first.
            state.jobs.sort_by_key(|job| job.id == id);
            let finished: Vec<u64> = state.jobs.iter().filter(|j| j.is_finished()).map(|j| j.id).collect();
            let dropped = finished[..finished.len().saturating_sub(FINISHED_JOBS_KEPT)].to_vec();
            state.jobs.retain(|job| !dropped.contains(&job.id));
            Ok(dropped)
        })?;
        // Another program may hold one of these files; a leftover is harmless.
        let _ = fs::remove_file(self.environment_path(id));
        for old in dropped {
            let _ = fs::remove_file(self.log_path(old));
        }
        Ok(())
    }

    /// Without its note a job must still be able to end, so a failure is ignored.
    pub fn note(&self, id: u64, note: &str) {
        if let Ok(mut log) = self.log(id) {
            let _ = writeln!(log, "gpu: {note}");
        }
    }

    pub fn log(&self, id: u64) -> Result<File> {
        Ok(OpenOptions::new().append(true).create(true).open(self.log_path(id))?)
    }

    pub fn log_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    fn environment_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.env"))
    }

    /// False once the folder was deleted. What is there now belongs to another runner.
    pub fn is_claimed_by(&self, claim: &File) -> bool {
        system::is_still_at(claim, &self.dir.join(CLAIM))
    }

    /// Held by the runner for as long as it lives. None if another runner has it.
    pub fn claim_runner(&self) -> Result<Option<File>> {
        let file = self.lock_file(CLAIM)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn lock(&self) -> Result<File> {
        let file = self.lock_file("state.lock")?;
        file.lock()?;
        Ok(file)
    }

    fn lock_file(&self, name: &str) -> Result<File> {
        let path = self.dir.join(name);
        let file = OpenOptions::new().write(true).create(true).truncate(false).open(&path);
        Ok(file.map_err(|e| cannot_write(&path, &e))?)
    }

    fn load(&self) -> Result<State> {
        let path = self.dir.join("state.json");
        let damaged = |reason: &dyn std::fmt::Display| {
            format!(
                "{} is damaged or was written by another version of gpu. Let that version finish its jobs, \
                 then delete the file: {reason}",
                path.display()
            )
        };
        let state: State = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| damaged(&e))?,
            Err(error) if error.kind() == ErrorKind::NotFound => State::default(),
            Err(error) => return Err(error.into()),
        };
        match state.jobs.iter().find(|job| !is_marker(&job.marker)) {
            Some(job) => Err(damaged(&format!("job {} has no proper marker", job.id)).into()),
            None => Ok(state),
        }
    }
}

/// A marker is searched for in every process, in WSL by a command that runs as root. Other text, or none,
/// could match processes that are not the job's.
fn is_marker(text: &str) -> bool {
    let parts: Vec<&str> = text.strip_suffix('.').unwrap_or_default().split('-').collect();
    let is_number = |part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    parts.len() == 3 && parts.iter().all(is_number)
}

fn cannot_write(path: &Path, error: &std::io::Error) -> String {
    format!("cannot write {}: {error}", path.display())
}

/// Windows ignores case in the names of environment variables.
pub fn take(environment: &mut Environment, name: &str) -> Option<String> {
    let is_it = |key: &&String| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            *key == name
        }
    };
    let name = environment.keys().find(is_it)?.clone();
    environment.remove(&name)
}

pub fn session() -> Option<String> {
    std::env::var("CLAUDE_CODE_SESSION_ID").ok()
}

pub fn now() -> u64 {
    since_epoch().as_secs()
}

fn nanos() -> u128 {
    since_epoch().as_nanos()
}

fn since_epoch() -> std::time::Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}
