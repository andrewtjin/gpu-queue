//! The one background process that runs the jobs. It exists only while a job is unfinished.

use crate::store::{DIR_VARIABLE, Environment, Job, Pause, Phase, State, Store, now};
use crate::tree::Tree;
use crate::{Result, vram, wsl};
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{Write, pipe};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio, id};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};

pub const START: &str = "start-runner";
pub const RUN: &str = "runner";
pub const MARKER: &str = "GPU_QUEUE_JOB";
const START_COUNT: &str = "GPU_QUEUE_START";
const HIDE_GPU: &str = "CUDA_VISIBLE_DEVICES";

const TICK: Duration = Duration::from_millis(250);
const MEMORY_CHECK_EVERY: Duration = Duration::from_secs(2);
const MOST_INTERRUPTIONS: u32 = 5;
pub const GIVEN_UP: i32 = 125;
pub const CANCELLED: i32 = 130;

const SIGN_IN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce";
const SIGN_IN_ENTRY: &str = "gpu-queue";

/// Starts a runner if jobs are unfinished and none is alive.
pub fn ensure(store: &Store) -> Result<()> {
    if store.read()?.unfinished().is_empty() || store.claim_runner()?.is_none() {
        return Ok(());
    }
    // The process in between exits at once, so ending the caller's process tree misses the runner.
    let status = hidden(START, CREATE_NO_WINDOW)?.status()?;
    if status.success() {
        Ok(())
    } else {
        Err("the background runner did not start".into())
    }
}

pub fn start_detached() -> Result<()> {
    if hidden(RUN, CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)?
        .spawn()
        .is_err()
    {
        hidden(RUN, CREATE_NO_WINDOW)?.spawn()?;
    }
    Ok(())
}

fn hidden(argument: &str, flags: u32) -> Result<Command> {
    // Otherwise the runner would hold the caller's output pipes open after the caller is gone.
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe { SetHandleInformation(GetStdHandle(stream), HANDLE_FLAG_INHERIT, 0) };
    }
    let mut command = Command::new(env::current_exe()?);
    command.arg(argument).creation_flags(flags);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

struct Active {
    id: u64,
    marker: String,
    tree: Tree,
    /// Set once the runner itself ends the job, whose exit code then means nothing.
    killed: bool,
}

pub fn run(store: &Store) -> Result<()> {
    let Some(claim) = claim(store)? else {
        return Ok(());
    };
    let mut claim = Some(claim);
    env::set_current_dir(&store.dir)?;
    recover(store)?;
    set_sign_in_entry(true)?;
    let mut active = None;
    let mut memory_checked = None;
    loop {
        match tick(store, &mut active, &mut memory_checked, &mut claim) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => {
                // Exiting would kill the running job over what may be a passing fault.
                let mut log = OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(store.dir.join("runner.log"))?;
                writeln!(log, "{} {error}", now())?;
                sleep(Duration::from_secs(1));
            }
        }
        sleep(TICK);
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
fn recover(store: &Store) -> Result<()> {
    for job in store.read()?.unfinished() {
        if matches!(job.phase, Phase::Running { .. }) {
            // Windows ended the job's own processes with the runner, but not the Linux ones.
            wsl::signal(&job.marker, "KILL");
        }
    }
    let ended = store.update(|state| {
        state.runner_pid = Some(id());
        let mut ended = Vec::new();
        for job in &mut state.jobs {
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

/// Returns true once nothing is left to do and the claim is released.
fn tick(
    store: &Store,
    active: &mut Option<Active>,
    memory_checked: &mut Option<Instant>,
    claim: &mut Option<File>,
) -> Result<bool> {
    if active.is_some() {
        supervise(store, active)?;
        return Ok(false);
    }
    let mut state = store.read()?;
    if state.jobs.iter().any(|job| matches!(job.phase, Phase::Running { .. })) {
        recover(store)?;
        return Ok(false);
    }
    if state.unfinished().is_empty() {
        let saved = store.update(|state| {
            if !state.unfinished().is_empty() {
                return Ok(());
            }
            set_sign_in_entry(false)?;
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
    if state.pause.is_some() || memory_checked.is_some_and(|at| at.elapsed() < MEMORY_CHECK_EVERY) {
        return Ok(false);
    }
    if let Some(next) = state.next_waiting() {
        *memory_checked = Some(Instant::now());
        // The driver resets now and then, so a failed reading only means not yet.
        if vram::read().is_ok_and(|gpu| gpu.used_mib < next.max_used_mib) {
            *memory_checked = None;
            *active = start(store, next.id)?;
        }
    }
    Ok(false)
}

fn start(store: &Store, id: u64) -> Result<Option<Active>> {
    // Opened first: while another program holds one of these files, the job stays in line.
    let mut log = store.log(id)?;
    let environment = store.environment(id);
    if environment.as_ref().is_err_and(is_held_by_another_program) {
        environment?;
        return Ok(None);
    }
    let job = store.update(|state: &mut State| {
        if state.pause.is_some() || state.next_waiting().is_none_or(|next| next.id != id) {
            return Ok(None);
        }
        let job = state.job(id)?;
        job.starts += 1;
        job.phase = Phase::Running {
            since: now(),
            frozen_at: None,
            cancel: false,
        };
        Ok(Some(job.clone()))
    })?;
    let Some(job) = job else { return Ok(None) };
    if job.starts > 1 {
        writeln!(log, "gpu: start {} of this job", job.starts)?;
    }
    match launch(store, &job, log, environment) {
        Ok(tree) => Ok(Some(Active {
            id,
            marker: job.marker,
            tree,
            killed: false,
        })),
        Err(error) => {
            store.finish(id, GIVEN_UP, Some(&format!("cannot start {}: {error}", job.command[0])))?;
            Ok(None)
        }
    }
}

fn is_held_by_another_program(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

fn launch(store: &Store, job: &Job, log: File, environment: std::io::Result<Environment>) -> Result<Tree> {
    let mut environment = environment.map_err(|e| format!("cannot read its saved environment: {e}"))?;
    environment.insert(MARKER.into(), job.marker.clone());
    environment.insert(START_COUNT.into(), job.starts.to_string());
    let given = take(&mut environment, "WSLENV").unwrap_or_default();
    let mut shared_with_wsl = vec![MARKER, START_COUNT];
    shared_with_wsl.extend(given.split(':').filter(|entry| !entry.is_empty()));
    match take(&mut environment, HIDE_GPU) {
        // WSL sets a variable that is listed but missing to empty text, which hides the GPU as well.
        Some(value) if value == "-1" => shared_with_wsl.retain(|entry| entry.split('/').next() != Some(HIDE_GPU)),
        Some(value) => _ = environment.insert(HIDE_GPU.into(), value),
        None => {}
    }
    environment.insert("WSLENV".into(), shared_with_wsl.join(":"));
    let errors = log.try_clone()?;
    // Programs take the NUL device for a console; a pipe with no writer reads as end of input.
    let (input, _) = pipe()?;
    // Windows looks up a relative program path from the folder of the process that starts it.
    env::set_current_dir(&job.dir).map_err(|e| format!("cannot enter {}: {e}", job.dir.display()))?;
    let mut command = Command::new(&job.command[0]);
    command.args(&job.command[1..]).env_clear().envs(environment);
    command.stdin(input).stdout(log).stderr(errors);
    let tree = Tree::start(&mut command, &job.marker);
    env::set_current_dir(&store.dir)?;
    Ok(tree?)
}

/// Windows ignores case in the names of environment variables.
fn take(environment: &mut Environment, name: &str) -> Option<String> {
    let name = environment.keys().find(|key| key.eq_ignore_ascii_case(name))?.clone();
    environment.remove(&name)
}

/// Empties `active` once the job is no longer running.
fn supervise(store: &Store, active: &mut Option<Active>) -> Result<()> {
    let Some(running) = active else { return Ok(()) };
    let id = running.id;
    let state = store.read()?;
    let Some(job) = state.jobs.iter().find(|job| job.marker == running.marker) else {
        running.tree.kill()?;
        *active = None;
        return Err(format!("job {id} was stopped because it is no longer in the queue").into());
    };
    if !running.killed
        && let Some(code) = running.tree.exit_code()?
    {
        // Windows ends the job's processes during a shutdown; the job is then unfinished, not failed.
        if code != 0 && unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
            return Ok(());
        }
        running.tree.kill()?;
        store.finish(id, code, None)?;
        *active = None;
        return Ok(());
    }
    let Phase::Running { frozen_at, cancel, .. } = job.phase else {
        return Err(format!("job {id} is running but not marked so").into());
    };
    if cancel || running.killed || state.pause == Some(Pause::Stop) {
        running.killed = true;
        running.tree.kill()?;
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
        } else {
            store.note(id, "stopped by gpu pause --stop; gpu resume starts it again");
        }
        *active = None;
        return Ok(());
    }
    match state.pause {
        Some(Pause::Freeze) if frozen_at.is_none() => {
            running.tree.freeze()?;
            mark_frozen(store, id)?;
        }
        None if frozen_at.is_some() => {
            running.tree.thaw();
            mark_thawed(store, id)?;
        }
        _ => {}
    }
    Ok(())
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

/// Windows removes a RunOnce entry as it runs it, so each new runner adds it again.
fn set_sign_in_entry(wanted: bool) -> Result<()> {
    if env::var_os(DIR_VARIABLE).is_some() {
        return Ok(());
    }
    let mut command = Command::new("reg");
    if wanted {
        let start = format!("\"{}\" {START}", env::current_exe()?.display());
        command.args(["add", SIGN_IN_KEY, "/v", SIGN_IN_ENTRY, "/d", &start, "/f"]);
    } else {
        command.args(["delete", SIGN_IN_KEY, "/v", SIGN_IN_ENTRY, "/f"]);
    }
    let output = command.output()?;
    if wanted && !output.status.success() {
        return Err(format!(
            "cannot add the sign-in entry: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}
