//! What the commands do. They only read and change the store; the runner acts on it.

use crate::devices::{Choices, Devices, Gpu};
use crate::runner::{self, CANCELLED, MARKER};
use crate::store::{Job, Pause, Phase, Request, State, Store, now, session};
use crate::{Result, system};
use std::fs::{self, File};
use std::io::{Read, Write, stdout};
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(250);
const FINISHED_JOBS_SHOWN: usize = 5;

pub fn setup(store: &Store, choices: Choices) -> Result<i32> {
    let is_running = |state: State| state.jobs.iter().any(|job| matches!(job.phase, Phase::Running { .. }));
    if choices.max_used_mib.is_none() && store.read().is_ok_and(is_running) {
        return Err(
            "a job of this queue is running, so how much memory is in use on a free GPU is unknown. \
             Run gpu setup again when no job runs, or pass --max-used-mib"
                .into(),
        );
    }
    let is_measured = choices.max_used_mib.is_none();
    let (devices, gpus, failed) = Devices::detect(choices)?;
    store.register(&devices)?;
    for line in failed {
        say!("not registered, because nvidia-smi says: {line}");
    }
    for (gpu, registered) in gpus.iter().zip(&devices.gpus) {
        match registered.max_used_mib {
            Some(limit) => say!(
                "registered GPU {}, {}: free when less than {limit} of its {} MiB are in use",
                gpu.index,
                gpu.name,
                gpu.total_mib.map_or("unknown".into(), |total| total.to_string())
            ),
            None => say!(
                "registered GPU {}, {}: it does not report its memory use, so it counts as free when no job of this queue has it",
                gpu.index,
                gpu.name
            ),
        }
    }
    if is_measured {
        say!("The limits allow for what is in use right now. If that is unusual, run gpu setup again later.");
    }
    if let Err(error) = runner::try_sign_in_entry(store) {
        say!("After a restart, run gpu status to start unfinished jobs again; it cannot happen by itself: {error}");
    }
    if fs::read_to_string("/proc/version").is_ok_and(|version| version.to_lowercase().contains("microsoft")) {
        say!(
            "This is WSL. A queue in Windows and a queue in WSL do not know of each other, so use only one of them; \
             the one in Windows can run WSL commands."
        );
    }
    Ok(0)
}

pub fn run(store: &Store, request: Request) -> Result<i32> {
    #[cfg(windows)]
    if let Some(argument) = system::rewritten_by_git_bash(&request.command) {
        tell!(
            "gpu: Git Bash rewrote a Linux path before gpu got it, so nothing was queued: {argument}\n\
             Put MSYS_NO_PATHCONV=1 in front of gpu run"
        );
        return Ok(2);
    }
    // A nested run would wait forever for the turn its own parent has.
    if std::env::var_os(MARKER).is_some() {
        let (program, args) = (&request.command[0], &request.command[1..]);
        let status = Command::new(program)
            .args(args)
            .status()
            .map_err(|e| format!("cannot start {program}: {e}"))?;
        return Ok(system::exit_code(status));
    }
    let registered = store.devices()?.gpus.len();
    if request.gpus > registered {
        return Err(too_few(request.gpus, registered).into());
    }
    if system::input_is_waiting()? {
        tell!(
            "gpu: a queued job gets no input, so nothing was queued; put it in a file that COMMAND reads. \
             If the input is not for COMMAND, as in a loop over a list, add < /dev/null"
        );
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
        let message = progress(store, &state, &job);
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

fn progress(store: &Store, state: &State, job: &Job) -> String {
    let registered = registered(store);
    let ahead: Vec<&Job> = state
        .unfinished()
        .into_iter()
        .take_while(|other| other.id != job.id)
        .filter(|other| other.gpus <= registered)
        .collect();
    let is_next = ahead.iter().all(|other| other.phase != Phase::Waiting);
    match (&job.phase, ahead.first()) {
        (Phase::Running { frozen_at: Some(_), .. }, _) => "paused, frozen in place".into(),
        (Phase::Running { .. }, _) => "running".into(),
        _ if job.gpus > registered => starts_when(store, job),
        _ if state.pause.is_some() => "waiting; the queue is paused until gpu resume".into(),
        (_, Some(_)) if is_next && registered > 1 => format!("next, {}", starts_when(store, job)),
        (_, Some(first)) => format!("waiting, {} ahead, first is {}", ahead.len(), plain(&first.name)),
        (_, None) => format!("first in line, {}", starts_when(store, job)),
    }
}

/// A computer without a setup counts as one with a single GPU.
fn registered(store: &Store) -> usize {
    store.devices().map_or(1, |devices| devices.gpus.len())
}

fn too_few(needed: usize, registered: usize) -> String {
    format!("it needs {needed} GPUs, and gpu setup registered {registered}")
}

fn starts_when(store: &Store, job: &Job) -> String {
    let devices = match store.devices() {
        Ok(devices) => devices,
        Err(error) => return format!("cannot start: {error}"),
    };
    match &devices.gpus[..] {
        few if few.len() < job.gpus => format!("cannot start: {}", too_few(job.gpus, few.len())),
        [only] => match only.max_used_mib {
            Some(usual) => format!(
                "starts when less than {} MiB of GPU memory is in use",
                job.max_used_mib.unwrap_or(usual)
            ),
            None => "starts when the GPU is free".into(),
        },
        several => {
            let what = if job.gpus == 1 {
                "runs no job and has"
            } else {
                "run no job and have"
            };
            format!(
                "starts when {} of the {} GPUs {what} enough free memory",
                job.gpus,
                several.len()
            )
        }
    }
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
    let registered = registered(store);
    store.update(|state| {
        let needed = state.job(id)?.gpus;
        if needed > registered {
            return Err(format!("job {id} cannot start: {}", too_few(needed, registered)).into());
        }
        state.move_to_front(id)
    })?;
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
    for job in state
        .jobs
        .iter()
        .filter(|job| matches!(job.phase, Phase::Running { .. }))
    {
        say!(
            "job {} ({}) is frozen and keeps its GPU memory; gpu pause --stop frees it",
            job.id,
            plain(&job.name)
        );
    }
    print_gpus(&gpus(store));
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
    let gpus = gpus(store);
    print_gpus(&gpus);
    let gpus = gpus.unwrap_or_default();
    match state.pause {
        Some(Pause::Freeze) => say!("queue: paused until gpu resume"),
        Some(Pause::Stop) => say!("queue: paused until gpu resume, running jobs stopped"),
        None if state.unfinished().is_empty() => say!("queue: empty"),
        None => {}
    }
    let registered = registered(store);
    let registered_ids: Vec<String> = store.devices().map_or(Vec::new(), |devices| {
        devices.gpus.into_iter().map(|gpu| gpu.uuid).collect()
    });
    let left = registered.saturating_sub(state.taken_gpus().len());
    let mut free_in = vec![0; registered.max(1)];
    for job in state.unfinished() {
        let name = plain(&job.name);
        let what = match &job.phase {
            Phase::Running {
                since,
                frozen_at,
                gpus: own,
                ..
            } => {
                let elapsed = frozen_at.unwrap_or_else(now).saturating_sub(*since) / 60;
                // No waiting job gets a GPU that the setup has dropped since.
                let kept = own.iter().filter(|id| registered_ids.contains(id)).count();
                take_turn(&mut free_in, kept, job.mins.saturating_sub(elapsed));
                let what = if frozen_at.is_some() { "frozen" } else { "running" };
                let place = if registered > 1 {
                    place(own, &gpus)
                } else {
                    String::new()
                };
                format!("{what}  {name}  {place}{elapsed} of ~{} min", job.mins)
            }
            _ if job.gpus > registered => format!("waiting  {name}  {}", starts_when(store, job)),
            _ => {
                let wait_mins = take_turn(&mut free_in, job.gpus, job.mins);
                let starts = match state.pause {
                    Some(_) => "starts after gpu resume".to_string(),
                    None if wait_mins == 0 && left >= job.gpus => starts_when(store, job),
                    None if wait_mins == 0 => "starts when a job ahead of it ends".into(),
                    None => format!("starts in ~{wait_mins} min"),
                };
                format!("waiting  {name}  ~{} min, {starts}", job.mins)
            }
        };
        say!("{:>4}  {what}  {}", job.id, plain(job.dir.display()));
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
            plain(&job.name),
            plain(job.dir.display())
        );
    }
    Ok(0)
}

/// A name or a folder as a terminal can show it; as it is, it could move the cursor or reverse a line.
fn plain(text: impl ToString) -> String {
    let steers = |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let shown = |c| if steers(c) { '?' } else { c };
    text.to_string().chars().map(shown).collect()
}

/// Gives a job the GPUs that are free first and returns in how many minutes that is.
fn take_turn(free_in: &mut [u64], gpus: usize, mins: u64) -> u64 {
    free_in.sort_unstable();
    let count = gpus.min(free_in.len());
    let own = &mut free_in[..count];
    let start = own.last().copied().unwrap_or(0);
    own.fill(start + mins);
    start
}

fn place(own: &[String], gpus: &[Gpu]) -> String {
    let indexes: Vec<String> = gpus
        .iter()
        .filter(|gpu| own.contains(&gpu.uuid))
        .map(|gpu| gpu.index.to_string())
        .collect();
    if indexes.is_empty() {
        // The setup has dropped it since.
        return String::new();
    }
    format!("on GPU {}, ", indexes.join(" and "))
}

fn gpus(store: &Store) -> Result<Vec<Gpu>> {
    store.devices()?.read()
}

fn print_gpus(gpus: &Result<Vec<Gpu>>) {
    let gpus = match gpus {
        Ok(gpus) => gpus,
        Err(error) => return say!("GPU: {error}"),
    };
    for gpu in gpus {
        let memory = match (gpu.used_mib, gpu.total_mib) {
            (Some(used), Some(total)) => format!("{used} of {total} MiB used"),
            _ => "memory use not reported".into(),
        };
        let busy = gpu.busy_percent.map_or(String::new(), |busy| format!(", {busy}% busy"));
        say!("GPU {}: {memory}{busy}", gpu.index);
    }
}
