mod input;
pub mod secret;
mod tree;

pub use input::is_waiting as input_is_waiting;
pub use tree::{Tree, kill_leftovers};

use crate::Result;
use crate::runner::RUN;
use std::env;
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};

const SIGN_IN_UNIT: &str = "gpu-queue.service";

pub fn state_folder() -> Result<PathBuf> {
    base_folder("XDG_STATE_HOME", ".local/state")
}

fn base_folder(variable: &str, below_home: &str) -> Result<PathBuf> {
    match env::var_os(variable) {
        Some(folder) if Path::new(&folder).is_absolute() => Ok(folder.into()),
        _ => Ok(Path::new(&env::var_os("HOME").ok_or("HOME is not set")?).join(below_home)),
    }
}

/// A folder that exists already keeps its permissions.
pub fn create_private_folder(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

pub fn spawn_hidden(command: &mut Command) -> std::io::Result<Child> {
    command.spawn()
}

/// Starts a command that goes on when the terminal it came from is closed.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    };
    command.spawn().map(drop)
}

/// Not needed here: a shutdown signals the runner and its job at the same moment, and the runner dies of it.
pub fn is_shutting_down() -> bool {
    false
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
    fs::create_dir_all(&wants)?;
    let program = env::current_exe()?.display().to_string();
    // systemd gives these characters a meaning of their own.
    let program = [("\\", "\\\\"), ("\"", "\\\""), ("%", "%%"), ("$", "$$")]
        .iter()
        .fold(program, |text, (from, to)| text.replace(from, to));
    fs::write(
        &unit,
        format!("[Unit]\nDescription=Unfinished GPU queue jobs\n\n[Service]\nExecStart=\"{program}\" {RUN}\n"),
    )?;
    except(ErrorKind::AlreadyExists, symlink(&unit, link))?;
    Ok(())
}

fn except(kind: ErrorKind, result: std::io::Result<()>) -> std::io::Result<()> {
    result.or_else(|error| if error.kind() == kind { Ok(()) } else { Err(error) })
}
