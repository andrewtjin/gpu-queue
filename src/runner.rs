//! The one background process that runs the jobs. It exists only while a job is unfinished.

use crate::devices::{Devices, Gpu, Share};
use crate::process::Process;
use crate::store::{DIR_VARIABLE, Environment, Job, Pause, Phase, State, Store, now, take};
use crate::{Result, system};
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{Write, pipe};
use std::process::{Command, Stdio, id};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

pub const START: &str = "start-runner";
pub const RUN: &str = "runner";
pub const MARKER: &str = "GPU_QUEUE_JOB";
const START_COUNT: &str = "GPU_QUEUE_START";
const VISIBLE_GPUS: &str = "CUDA_VISIBLE_DEVICES";
const GPU_ORDER: &str = "CUDA_DEVICE_ORDER";

const TICK: Duration = Duration::from_millis(250);
const MEMORY_CHECK_EVERY: Duration = Duration::from_secs(2);
const MOST_INTERRUPTIONS: u32 = 5;
/// What a job has at a sign-out before it is killed; systemd kills the runner after 90 seconds.
const TIME_TO_SAVE: Duration = Duration::from_secs(60);
pub const GIVEN_UP: i32 = 125;
pub const CANCELLED: i32 = 130;

/// Starts a runner if jobs are unfinished and none is alive.
pub fn ensure(store: &Store) -> Result<()> {
    if store.read()?.unfinished().is_empty() || store.claim_runner()?.is_none() {
        return Ok(());
    }
    // The process in between exits at once, so ending the caller's process tree misses the runner.
    let status = system::spawn_hidden(&mut this_program(START)?)?.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err("the background runner did not start".into())
    }
}

pub fn start_detached() -> Result<()> {
    Ok(system::spawn_detached(&mut this_program(RUN)?)?)
}

fn this_program(argument: &str) -> Result<Command> {
    let mut command = Command::new(system::this_program()?);
    // A job may be the one that starts the runner, which must not be taken for a part of it.
    command.arg(argument).env_remove(MARKER);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

struct Active {
    id: u64,
    marker: String,
    process: Process,
    /// Set once the runner itself ends the job, whose exit code then means nothing.
    killed: bool,
}

pub fn run(store: &Store) -> Result<()> {
    let Some(claim) = claim(store)? else {
        return Ok(());
    };
    if let Err(error) = store.read() {
        // The claim would keep out the runner of the version that can read it.
        note_fault(store, &error.to_string());
        return Ok(());
    }
    let mut claim = Some(claim);
    #[cfg(target_os = "linux")]
    system::catch_end_signal();
    env::set_current_dir(&store.dir)?;
    let mut active = Vec::new();
    let mut check = MemoryCheck::default();
    for prepared in [recover(store, &active), set_sign_in_entry(true)] {
        if let Err(error) = prepared {
            note_fault(store, &error.to_string());
        }
    }
    let mut last_fault = String::new();
    loop {
        if claim.as_ref().is_some_and(|claim| !store.is_claimed_by(claim)) {
            return Ok(());
        }
        match tick(store, &mut active, &mut check, &mut claim) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                // Exiting would kill the running jobs over what may be a passing fault.
                let fault = error.to_string();
                if fault != last_fault {
                    note_fault(store, &fault);
                    last_fault = fault;
                }
                sleep(Duration::from_secs(1));
            }
        }
        sleep(TICK);
    }
}

/// The fault may be that nothing can be written, so a failure is ignored.
fn note_fault(store: &Store, fault: &str) {
    let path = store.dir.join("runner.log");
    if let Ok(mut log) = OpenOptions::new().append(true).create(true).open(path) {
        let _ = writeln!(log, "{} {fault}", now());
    }
}

/// Reads the GPUs in a thread, because nvidia-smi can hang and the running jobs must be looked after.
#[derive(Default)]
struct MemoryCheck {
    thread: Option<JoinHandle<Option<Vec<Gpu>>>>,
    last: Option<Instant>,
}

impl MemoryCheck {
    /// The GPUs as they were a moment ago. None until a reading is done, and if it failed, because the
    /// driver resets now and then.
    fn poll(&mut self, devices: &Devices) -> Option<Vec<Gpu>> {
        if let Some(thread) = self.thread.take_if(|thread| thread.is_finished()) {
            return thread.join().ok().flatten();
        }
        let is_due = self.last.is_none_or(|at| at.elapsed() >= MEMORY_CHECK_EVERY);
        if self.thread.is_none() && is_due {
            self.last = Some(Instant::now());
            let devices = devices.clone();
            self.thread = Some(thread::spawn(move || devices.read_all().ok()));
        }
        None
    }
}

fn claim(store: &Store) -> Result<Option<File>> {
    // A command that checks for a runner holds the claim for an instant.
    for _ in 0..10 {
        if let Some(claim) = store.claim_runner()? {
            return Ok(Some(claim));
        }
        sleep(Duration::from_millis(50));
    }
    Ok(None)
}

/// A job marked as running that this runner does not have was cut off by a reboot, a crash or a failed write.
fn recover(store: &Store, active: &[Active]) -> Result<()> {
    let state = store.read()?;
    for job in state.jobs.iter().filter(|job| is_cut_off(job, active)) {
        system::kill_leftovers(&job.marker);
    }
    let ended = store.update(|state| {
        state.runner_pid = Some(id());
        let mut ended = Vec::new();
        for job in state.jobs.iter_mut().filter(|job| is_cut_off(job, active)) {
            let Phase::Running { cancel, .. } = job.phase else {
                continue;
            };
            if cancel {
                ended.push((job.id, CANCELLED, "cancelled".to_string()));
                continue;
            }
            job.phase = Phase::Waiting;
            job.interruptions += 1;
            if job.interruptions >= MOST_INTERRUPTIONS {
                let note = format!("given up after {MOST_INTERRUPTIONS} interruptions");
                ended.push((job.id, GIVEN_UP, note));
            }
        }
        Ok(ended)
    })?;
    for (id, code, note) in ended {
        store.finish(id, code, Some(&note))?;
    }
    Ok(())
}

fn is_cut_off(job: &Job, active: &[Active]) -> bool {
    matches!(job.phase, Phase::Running { .. }) && active.iter().all(|own| own.marker != job.marker)
}

/// Returns true once nothing is left to do and the claim is released.
fn tick(store: &Store, active: &mut Vec<Active>, check: &mut MemoryCheck, claim: &mut Option<File>) -> Result<bool> {
    // Kept only if a job could start now, or one would start later on the free memory of before a pause.
    let last_check = std::mem::take(check);
    let mut supervised = Ok(());
    active.retain_mut(|own| match supervise(store, own) {
        Ok(goes_on) => goes_on,
        Err(error) => {
            supervised = Err(error);
            true
        }
    });
    supervised?;
    let mut state = store.read()?;
    if state.jobs.iter().any(|job| is_cut_off(job, active)) {
        recover(store, active)?;
        return Ok(false);
    }
    if active.is_empty() && state.unfinished().is_empty() {
        let saved = store.update(|state| {
            if !state.unfinished().is_empty() {
                return Ok(());
            }
            if let Err(error) = set_sign_in_entry(false) {
                note_fault(store, &error.to_string());
            }
            state.runner_pid = None;
            // Released under the store's lock, so whoever queues the next job sees that no runner is left.
            *claim = None;
            Ok(())
        });
        // Without its claim it must end even if the save failed, or a second runner would work beside it.
        return if claim.is_none() {
            Ok(true)
        } else {
            saved.map(|()| false)
        };
    }
    if system::told_to_end().is_some() {
        return Ok(active.is_empty());
    }
    if state.pause.is_some() {
        return Ok(false);
    }
    let taken = state.taken_gpus();
    let Ok(devices) = store.devices() else {
        return Ok(false);
    };
    let registered = devices.gpus.len();
    let Some(next) = state.next_waiting(registered) else {
        return Ok(false);
    };
    let left = devices.gpus.iter().filter(|gpu| !taken.contains(&gpu.uuid)).count();
    if left < next.gpus {
        return Ok(false);
    }
    *check = last_check;
    if let Some(gpus) = check.poll(&devices)
        && let Some(share) = devices.free(&gpus, next.gpus, next.max_used_mib, &taken)
    {
        check.last = None;
        active.extend(start(store, next.id, share, registered)?);
    }
    Ok(false)
}

fn start(store: &Store, id: u64, share: Share, registered: usize) -> Result<Option<Active>> {
    // Opened first: while another program holds one of these files, the job stays in line.
    let mut log = store.log(id)?;
    let environment = store.environment(id);
    if environment.as_ref().is_err_and(system::is_held_by_another_program) {
        environment?;
        return Ok(None);
    }
    let job = store.update(|state: &mut State| {
        if state.pause.is_some() || state.next_waiting(registered).is_none_or(|next| next.id != id) {
            return Ok(None);
        }
        let job = state.job(id)?;
        job.starts += 1;
        job.phase = Phase::Running {
            since: now(),
            frozen_at: None,
            cancel: false,
            gpus: share.uuids,
        };
        Ok(Some(job.clone()))
    })?;
    let Some(job) = job else { return Ok(None) };
    if job.starts > 1 {
        writeln!(log, "gpu: start {} of this job", job.starts)?;
    }
    match launch(store, &job, share.visible, log, environment) {
        Ok(process) => Ok(Some(Active {
            id,
            marker: job.marker,
            process,
            killed: false,
        })),
        Err(error) => {
            store.finish(id, GIVEN_UP, Some(&format!("cannot start {}: {error}", job.command[0])))?;
            Ok(None)
        }
    }
}

fn launch(
    store: &Store,
    job: &Job,
    visible: Option<String>,
    log: File,
    environment: std::io::Result<Environment>,
) -> Result<Process> {
    let mut environment = environment.map_err(|e| format!("cannot read its saved environment: {e}"))?;
    environment.insert(MARKER.into(), job.marker.clone());
    environment.insert(START_COUNT.into(), job.starts.to_string());
    let given = take(&mut environment, VISIBLE_GPUS);
    if visible.is_some() {
        // CUDA numbers the fastest GPU 0 unless told to count as nvidia-smi does.
        environment.insert(GPU_ORDER.into(), "PCI_BUS_ID".into());
    }
    // -1, or empty text on Linux, hides the GPUs from everything that does not go through the queue.
    if let Some(value) = visible.or(given.filter(|value| !["", "-1"].contains(&value.as_str()))) {
        environment.insert(VISIBLE_GPUS.into(), value);
    }
    #[cfg(windows)]
    system::share_with_wsl(&mut environment, &[MARKER, START_COUNT, VISIBLE_GPUS, GPU_ORDER]);
    // Programs take the NUL device for a console; a pipe with no writer reads as end of input.
    let (input, _) = pipe()?;
    // Windows looks up a relative program path from the folder of the process that starts it.
    env::set_current_dir(&job.dir).map_err(|e| format!("cannot enter {}: {e}", job.dir.display()))?;
    let mut command = system::job_command(&job.command)?;
    command.env_clear().envs(environment);
    command.stdin(input);
    let process = Process::start(command, &job.marker, log);
    env::set_current_dir(&store.dir)?;
    Ok(process?)
}

/// Returns false once the job is no longer running.
fn supervise(store: &Store, running: &mut Active) -> Result<bool> {
    let id = running.id;
    let state = store.read()?;
    let Some(job) = state.jobs.iter().find(|job| job.marker == running.marker) else {
        running.process.kill()?;
        note_fault(
            store,
            &format!("job {id} was stopped because it is no longer in the queue"),
        );
        return Ok(false);
    };
    let told_to_end = system::told_to_end();
    let mut must_stop = running.killed || told_to_end.is_some_and(|since| since > TIME_TO_SAVE);
    if !running.killed
        && let Some(code) = running.process.exit_code()?
    {
        match told_to_end {
            // The job was told too. It may have saved and left, so even 0 does not mean that it is done.
            Some(_) => must_stop = true,
            // A job that a shutdown ended is unfinished, not failed.
            None if code != 0 && system::is_shutting_down() => return Ok(true),
            None => {
                running.process.kill()?;
                store.finish(id, code, None)?;
                return Ok(false);
            }
        }
    }
    let Phase::Running { frozen_at, cancel, .. } = job.phase else {
        return Err(format!("job {id} is running but not marked so").into());
    };
    if cancel || must_stop || state.pause == Some(Pause::Stop) {
        running.killed = true;
        running.process.kill()?;
        // The cancel may have come while the job was being killed, so it is read again here.
        let cancelled = store.update(|state| {
            let job = state.job(id)?;
            let cancelled = matches!(job.phase, Phase::Running { cancel: true, .. });
            if !cancelled {
                job.phase = Phase::Waiting;
            }
            Ok(cancelled)
        })?;
        if cancelled {
            store.finish(id, CANCELLED, Some("cancelled"))?;
        } else if told_to_end.is_some() {
            store.note(
                id,
                "stopped by a sign-out or a shutdown; it starts again at the next sign-in",
            );
        } else {
            store.note(id, "stopped by gpu pause --stop; gpu resume starts it again");
        }
        return Ok(false);
    }
    match state.pause {
        Some(Pause::Freeze) if frozen_at.is_none() => {
            running.process.freeze()?;
            mark_frozen(store, id)?;
        }
        None if frozen_at.is_some() => {
            running.process.thaw();
            mark_thawed(store, id)?;
        }
        _ => {}
    }
    Ok(true)
}

fn mark_frozen(store: &Store, id: u64) -> Result<()> {
    store.update(|state| {
        if let Phase::Running { frozen_at, .. } = &mut state.job(id)?.phase {
            *frozen_at = Some(now());
        }
        Ok(())
    })
}

/// Moves the job's start forward by the time it was frozen, so that time is not counted as run time.
fn mark_thawed(store: &Store, id: u64) -> Result<()> {
    store.update(|state| {
        if let Phase::Running { since, frozen_at, .. } = &mut state.job(id)?.phase {
            *since += frozen_at.take().map_or(0, |at| now().saturating_sub(at));
        }
        Ok(())
    })
}

/// Fails if no sign-in entry can be made on this computer.
pub fn try_sign_in_entry(store: &Store) -> Result<()> {
    // A living runner has made its own.
    let Some(_claim) = store.claim_runner()? else {
        return Ok(());
    };
    set_sign_in_entry(true)?;
    if store.read().is_ok_and(|state| state.unfinished().is_empty()) {
        set_sign_in_entry(false)?;
    }
    Ok(())
}

/// The entry starts a runner again when the user signs in after a restart.
fn set_sign_in_entry(wanted: bool) -> Result<()> {
    // It would not know of a folder chosen by a variable.
    if env::var_os(DIR_VARIABLE).is_some() {
        return Ok(());
    }
    system::set_sign_in_entry(wanted)
}
