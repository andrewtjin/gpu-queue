mod input;
mod keeper;
mod limits;
mod processes;
pub mod secret;
mod tree;

pub use input::is_waiting as input_is_waiting;
pub use keeper::{KEEP, keep};
pub use limits::note as note_umask_and_limits;
pub use tree::{Tree, kill_leftovers};

use crate::Result;
use crate::runner::RUN;
use std::env;
use std::fs::{self, DirBuilder, File, Metadata};
use std::io::{Error, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const SIGN_IN_UNIT: &str = "gpu-queue.service";
const LONGEST_WAIT_FOR_DEATH: Duration = Duration::from_secs(10);

static TOLD_TO_END: AtomicBool = AtomicBool::new(false);

/// A caller that ignores SIGCHLD passes that on, and then no program can wait for another.
pub fn expect_children() {
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

/// From now on the signal that a sign-out or a shutdown sends only starts `told_to_end`.
pub fn catch_end_signal() {
    extern "C" fn note(_: i32) {
        TOLD_TO_END.store(true, Ordering::Relaxed);
    }
    unsafe { libc::signal(libc::SIGTERM, note as *const () as libc::sighandler_t) };
}

/// How long ago this program was told to end.
pub fn told_to_end() -> Option<Duration> {
    static SINCE: OnceLock<Instant> = OnceLock::new();
    TOLD_TO_END
        .load(Ordering::Relaxed)
        .then(|| SINCE.get_or_init(Instant::now).elapsed())
}

/// Where this program is, or the one that an update put in its place.
pub fn this_program() -> std::io::Result<PathBuf> {
    let path = env::current_exe()?;
    Ok(match path.to_str().and_then(|path| path.strip_suffix(" (deleted)")) {
        Some(path) => path.into(),
        None => path,
    })
}

pub fn job_command(words: &[String]) -> std::io::Result<Command> {
    let mut command = Command::new(this_program()?);
    command.arg(KEEP).args(words);
    Ok(command)
}

pub fn state_folder() -> Result<PathBuf> {
    base_folder("XDG_STATE_HOME", ".local/state")
}

fn base_folder(variable: &str, below_home: &str) -> Result<PathBuf> {
    match env::var_os(variable) {
        Some(folder) if Path::new(&folder).is_absolute() => Ok(folder.into()),
        _ => Ok(Path::new(&env::var_os("HOME").ok_or("HOME is not set")?).join(below_home)),
    }
}

/// Whoever can write to the folder can add a job, and whoever can read it sees what every job printed. So a
/// folder that exists already must be the user's alone too.
pub fn create_private_folder(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let about = path.metadata()?;
    if about.uid() != unsafe { libc::geteuid() } {
        return Err(Error::other("it belongs to another user. Choose a folder of your own"));
    }
    if about.mode() & 0o077 != 0 {
        return Err(Error::other("other users can open it. Run chmod 700 on it"));
    }
    Ok(())
}

pub fn spawn_hidden(command: &mut Command) -> std::io::Result<Child> {
    command.spawn()
}

/// Starts a command that goes on when the terminal it came from is closed.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    // It must not keep what its first caller has open, such as a lock.
    for entry in fs::read_dir("/proc/self/fd")?.flatten() {
        if let Some(file @ 3..) = entry.file_name().to_str().and_then(|name| name.parse().ok()) {
            unsafe { libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    }
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    };
    command.spawn().map(drop)
}

/// Not needed here: a shutdown tells the runner to end.
pub fn is_shutting_down() -> bool {
    false
}

/// False once the file was deleted, even if another has its place now.
pub fn is_still_at(file: &File, path: &Path) -> bool {
    let id = |about: Metadata| (about.dev(), about.ino());
    match (file.metadata(), path.metadata()) {
        (Ok(held), Ok(found)) => id(held) == id(found),
        (_, Err(error)) => error.kind() != ErrorKind::NotFound,
        _ => true,
    }
}

/// Linux lets programs share any file.
pub fn is_held_by_another_program(_: &std::io::Error) -> bool {
    false
}

pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(128 + status.signal().unwrap_or(0))
}

/// A systemd user unit that the next sign-in starts.
pub fn set_sign_in_entry(wanted: bool) -> Result<()> {
    let units = base_folder("XDG_CONFIG_HOME", ".config")?.join("systemd/user");
    let wants = units.join("default.target.wants");
    let (unit, link) = (units.join(SIGN_IN_UNIT), wants.join(SIGN_IN_UNIT));
    if !wanted {
        for path in [link, unit] {
            except(ErrorKind::NotFound, fs::remove_file(path))?;
        }
        return Ok(());
    }
    let program = this_program()?.display().to_string();
    if program.contains(|c: char| c.is_control() || ['\\', '"', '\''].contains(&c)) {
        return Err(format!(
            "systemd takes no program from a path with a quote, a backslash or a line break: {program:?}"
        )
        .into());
    }
    let program = program.replace('%', "%%");
    fs::create_dir_all(&wants).map_err(|e| format!("cannot create {}: {e}", wants.display()))?;
    fs::write(
        &unit,
        format!(
            "[Unit]\nDescription=Unfinished GPU queue jobs\n\n[Service]\nExecStart=\"{program}\" {RUN}\nTimeoutStopSec=90\n"
        ),
    )?;
    except(ErrorKind::AlreadyExists, symlink(&unit, link))?;
    Ok(())
}

fn except(kind: ErrorKind, result: std::io::Result<()>) -> std::io::Result<()> {
    result.or_else(|error| if error.kind() == kind { Ok(()) } else { Err(error) })
}
