//! What the commands do. They only read and change the store; the runner acts on it.

use crate::runner::{self, CANCELLED, MARKER};
use crate::store::{Job, Pause, Phase, Request, State, Store, now, session};
use crate::{Result, input, vram};
use std::fs::File;
use std::io::{Read, Write, stdout};
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(250);
const FINISHED_JOBS_SHOWN: usize = 5;

pub fn run(store: &Store, request: Request) -> Result<i32> {
    // A nested run would wait forever for the turn its own parent has.
    if std::env::var_os(MARKER).is_some() {
        let (program, args) = (&request.command[0], &request.command[1..]);
        let status = Command::new(program)
            .args(args)
            .status()
            .map_err(|e| format!("cannot start {program}: {e}"))?;
        return Ok(status.code().unwrap_or(runner::GIVEN_UP));
    }
    if input::is_waiting()? {
        tell!("gpu: a queued job gets no input, so nothing was queued; put it in a file that COMMAND reads");
        return Ok(2);
    }
    let id = store.submit(request)?;
    runner::ensure(store)?;
    tell!(
        "gpu: job {id} queued. It continues if this command stops; gpu wait {id} follows it again, gpu cancel {id} stops it"
    );
    follow_from(store, id, 0)
}

pub fn follow(store: &Store, id: u64) -> Result<i32> {
    store.read()?.job(id)?;
    let path = store.log_path(id);
    tell!("gpu: output so far is in {}", path.display());
    follow_from(store, id, path.metadata()?.len())
}

fn follow_from(store: &Store, id: u64, offset: u64) -> Result<i32> {
    let mut log = File::open(store.log_path(id))?;
    std::io::Seek::seek(&mut log, std::io::SeekFrom::Start(offset))?;
    let mut last = String::new();
    loop {
        runner::ensure(store)?;
        let mut state = store.read()?;
        let job = state.job(id)?.clone();
        pass_on(&mut log)?;
        if let Phase::Finished { code } = job.phase {
            return Ok(code);
        }
        let message = progress(&state, &job);
        if message != last {
            tell!("gpu: {message}");
            last = message;
        }
        sleep(POLL);
    }
}

fn pass_on(log: &mut File) -> Result<()> {
    let mut chunk = [0; 65536];
    loop {
        let length = log.read(&mut chunk)?;
        // A reader such as head may be gone; the job's exit code is still to be returned.
        let _ = stdout().write_all(&chunk[..length]);
        if length == 0 {
            let _ = stdout().flush();
            return Ok(());
        }
    }
}

fn progress(state: &State, job: &Job) -> String {
    let ahead: Vec<&Job> = state
        .unfinished()
        .into_iter()
        .take_while(|other| other.id != job.id)
        .collect();
    match (&job.phase, ahead.first()) {
        (Phase::Running { frozen_at: Some(_), .. }, _) => "paused, frozen in place".into(),
        (Phase::Running { .. }, _) => "running".into(),
        _ if state.pause.is_some() => "waiting; the queue is paused until gpu resume".into(),
        (_, Some(first)) => format!("waiting, {} ahead, first is {}", ahead.len(), first.name),
        (_, None) => format!("first in line, {}", starts_when(job)),
    }
}

fn starts_when(job: &Job) -> String {
    format!("starts when less than {} MiB of GPU memory is in use", job.max_used_mib)
}

pub fn cancel(store: &Store, id: u64) -> Result<i32> {
    let was_waiting = store.update(|state| {
        let job = state.job(id)?;
        if session().is_some() && job.session != session() {
            return Err(format!("job {id} was not queued by this session. Ask the user to cancel it").into());
        }
        match &mut job.phase {
            Phase::Finished { .. } => Err(format!("job {id} has already finished").into()),
            Phase::Running { cancel, .. } => {
                *cancel = true;
                Ok(false)
            }
            Phase::Waiting => {
                // Finished at once so that the runner cannot start it meanwhile.
                job.phase = Phase::Finished { code: CANCELLED };
                Ok(true)
            }
        }
    })?;
    if was_waiting {
        store.finish(id, CANCELLED, Some("cancelled"))?;
    }
    let mut state = wait_for_runner(store, |state| Ok(state.job(id)?.is_finished()))?;
    if state.job(id)?.phase != (Phase::Finished { code: CANCELLED }) {
        return Err(format!("job {id} finished before it could be cancelled").into());
    }
    say!("job {id} is cancelled");
    Ok(0)
}

pub fn first(store: &Store, id: u64) -> Result<i32> {
    store.update(|state| state.move_to_front(id))?;
    say!("job {id} is next");
    Ok(0)
}

pub fn pause(store: &Store, how: Pause) -> Result<i32> {
    let state = set_pause(store, Some(how), |state| {
        state.jobs.iter().all(|job| match job.phase {
            Phase::Running { frozen_at, .. } => frozen_at.is_some() && how == Pause::Freeze,
            _ => true,
        })
    })?;
    say!("paused; nothing starts until gpu resume");
    if let Some(job) = state.jobs.iter().find(|job| matches!(job.phase, Phase::Running { .. })) {
        say!(
            "job {} ({}) is frozen and keeps its GPU memory; gpu pause --stop frees it",
            job.id,
            job.name
        );
    }
    print_gpu();
    Ok(0)
}

pub fn resume(store: &Store) -> Result<i32> {
    set_pause(store, None, |state| {
        state
            .jobs
            .iter()
            .all(|job| !matches!(job.phase, Phase::Running { frozen_at: Some(_), .. }))
    })?;
    say!("resumed");
    Ok(0)
}

/// Returns once the runner has acted on it, or fails if another command changes the pause first.
fn set_pause(store: &Store, pause: Option<Pause>, acted: impl Fn(&State) -> bool) -> Result<State> {
    store.update(|state| {
        state.pause = pause;
        Ok(())
    })?;
    let state = wait_for_runner(store, |state| Ok(state.pause != pause || acted(state)))?;
    if state.pause != pause {
        return Err("another pause or resume came right after this one and replaced it; see gpu status".into());
    }
    Ok(state)
}

fn wait_for_runner(store: &Store, done: impl Fn(&mut State) -> Result<bool>) -> Result<State> {
    loop {
        runner::ensure(store)?;
        let mut state = store.read()?;
        if done(&mut state)? {
            return Ok(state);
        }
        sleep(POLL);
    }
}

pub fn status(store: &Store) -> Result<i32> {
    runner::ensure(store)?;
    let state = store.read()?;
    print_gpu();
    if let Some(pid) = state.runner_pid
        && store.claim_runner()?.is_none()
    {
        say!("runner: pid {pid}");
    }
    match state.pause {
        Some(Pause::Freeze) => say!("queue: paused until gpu resume"),
        Some(Pause::Stop) => say!("queue: paused until gpu resume, running job stopped"),
        None if state.unfinished().is_empty() => say!("queue: empty"),
        None => {}
    }
    let mut wait_mins = 0;
    for job in state.unfinished() {
        let (what, left) = match job.phase {
            Phase::Running { since, frozen_at, .. } => {
                let elapsed = frozen_at.unwrap_or_else(now).saturating_sub(since) / 60;
                let what = if frozen_at.is_some() { "frozen" } else { "running" };
                (
                    format!("{what}  {}  {elapsed} of ~{} min", job.name, job.mins),
                    job.mins.saturating_sub(elapsed),
                )
            }
            _ => {
                let starts = match state.pause {
                    Some(_) => "starts after gpu resume".to_string(),
                    None if state.unfinished()[0].id == job.id => starts_when(job),
                    None => format!("starts in ~{wait_mins} min"),
                };
                (format!("waiting  {}  ~{} min, {starts}", job.name, job.mins), job.mins)
            }
        };
        say!("{:>4}  {what}  {}", job.id, job.dir.display());
        wait_mins += left;
    }
    let finished: Vec<(&Job, i32)> = state
        .jobs
        .iter()
        .filter_map(|job| match job.phase {
            Phase::Finished { code } => Some((job, code)),
            _ => None,
        })
        .collect();
    for (job, code) in finished.iter().rev().take(FINISHED_JOBS_SHOWN) {
        say!(
            "{:>4}  finished  {}  exit code {code}  {}",
            job.id,
            job.name,
            job.dir.display()
        );
    }
    Ok(0)
}

fn print_gpu() {
    match vram::read() {
        Ok(gpu) => say!(
            "GPU: {} of {} MiB used, {}% busy",
            gpu.used_mib,
            gpu.total_mib,
            gpu.busy_percent
        ),
        Err(error) => say!("GPU: {error}"),
    }
}
