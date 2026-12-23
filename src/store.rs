//! The queue as it is on disk. Every change is made under one lock and replaces the state
//! file whole, so a power cut leaves either the old queue or the new one.

use crate::{Result, secret};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DIR_VARIABLE: &str = "GPU_QUEUE_DIR";
const FINISHED_JOBS_KEPT: usize = 100;

pub struct Request {
    pub name: String,
    pub mins: u64,
    pub max_used_mib: u64,
    pub command: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    pub pause: Option<Pause>,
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
    pub max_used_mib: u64,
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

    /// The running job, then the waiting ones in the order they will run.
    pub fn unfinished(&self) -> Vec<&Job> {
        let mut jobs: Vec<&Job> = self.jobs.iter().filter(|job| !job.is_finished()).collect();
        jobs.sort_by_key(|job| job.phase == Phase::Waiting);
        jobs
    }

    pub fn next_waiting(&mut self) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.phase == Phase::Waiting)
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
            Some(dir) => PathBuf::from(dir),
            None => Path::new(&std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?).join("gpu-queue"),
        };
        fs::create_dir_all(&dir)?;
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
        let new = self.dir.join("state.new");
        let mut file = File::create(&new)?;
        file.write_all(&serde_json::to_vec_pretty(&state)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(new, self.dir.join("state.json"))?;
        Ok(result)
    }

    pub fn submit(&self, request: Request) -> Result<u64> {
        let mut environment = BTreeMap::new();
        for (name, value) in std::env::vars_os() {
            let (Ok(name), Ok(value)) = (name.clone().into_string(), value.into_string()) else {
                return Err(format!("environment variable {name:?} is not valid Unicode").into());
            };
            environment.insert(name, value);
        }
        let environment = secret::protect(&serde_json::to_vec(&environment)?)?;
        let dir = std::env::current_dir()?;
        self.update(|state| {
            state.last_id += 1;
            let id = state.last_id;
            fs::write(self.environment_path(id), environment)?;
            File::create(self.log_path(id))?;
            state.jobs.push(Job {
                id,
                name: request.name,
                mins: request.mins,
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

    pub fn environment(&self, id: u64) -> Result<BTreeMap<String, String>> {
        let bytes = secret::unprotect(&fs::read(self.environment_path(id))?)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Ends a job. `note` goes to its log, where whoever follows it will see it.
    pub fn finish(&self, id: u64, code: i32, note: Option<&str>) -> Result<()> {
        if let Some(note) = note {
            self.note(id, note)?;
        }
        self.update(|state| {
            state.job(id)?.phase = Phase::Finished { code };
            let mut finished: Vec<u64> = state.jobs.iter().filter(|j| j.is_finished()).map(|j| j.id).collect();
            finished.sort_unstable();
            let excess = finished.len().saturating_sub(FINISHED_JOBS_KEPT);
            for old in &finished[..excess] {
                remove_if_there(&self.log_path(*old))?;
            }
            state.jobs.retain(|job| !finished[..excess].contains(&job.id));
            remove_if_there(&self.environment_path(id))
        })
    }

    pub fn note(&self, id: u64, note: &str) -> Result<()> {
        Ok(writeln!(self.log(id)?, "gpu: {note}")?)
    }

    pub fn log(&self, id: u64) -> Result<File> {
        // Git Bash programs cannot write to a handle opened for appending only.
        let mut log = OpenOptions::new().write(true).open(self.log_path(id))?;
        log.seek(SeekFrom::End(0))?;
        Ok(log)
    }

    pub fn log_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    fn environment_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.env"))
    }

    /// Held by the runner for as long as it lives. None if another runner has it.
    pub fn claim_runner(&self) -> Result<Option<File>> {
        let file = self.lock_file("runner.lock")?;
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
        Ok(OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join(name))?)
    }

    fn load(&self) -> Result<State> {
        match fs::read(self.dir.join("state.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(error.into()),
        }
    }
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

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
