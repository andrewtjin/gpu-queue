mod input;
pub mod secret;
mod tree;
mod wsl;

pub use input::is_waiting as input_is_waiting;
pub use tree::Tree;
pub use wsl::{rewritten_by_git_bash, share as share_with_wsl};

use crate::Result;
use crate::runner::START;
use std::env;
use std::fs::{self, File};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;
use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};

const SIGN_IN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce";
const SIGN_IN_ENTRY: &str = "gpu-queue";

pub fn state_folder() -> Result<PathBuf> {
    Ok(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?.into())
}

pub fn create_private_folder(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

/// Starts a command that needs no console and does not keep this program's output open.
pub fn spawn_hidden(command: &mut Command) -> std::io::Result<std::process::Child> {
    // Otherwise the runner would hold the caller's output pipes open after the caller is gone.
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe { SetHandleInformation(GetStdHandle(stream), HANDLE_FLAG_INHERIT, 0) };
    }
    command.creation_flags(CREATE_NO_WINDOW).spawn()
}

/// Like `spawn_hidden`, and the command goes on when whatever started this program is ended.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    if command
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .is_err()
    {
        spawn_hidden(command)?;
    }
    Ok(())
}

/// Windows ended the processes of a dead runner's job with the runner, but not the Linux ones.
pub fn kill_leftovers(marker: &str) {
    wsl::signal(marker, "KILL");
}

pub fn this_program() -> std::io::Result<PathBuf> {
    env::current_exe()
}

pub fn job_command(words: &[String]) -> std::io::Result<Command> {
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    Ok(command)
}

/// Windows ends the runner without a word.
pub fn told_to_end() -> Option<Duration> {
    None
}

/// Windows ends the job's processes before the runner during a shutdown.
pub fn is_shutting_down() -> bool {
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// Windows does not delete a folder that a program works in.
pub fn is_still_at(_: &File, _: &Path) -> bool {
    true
}

pub fn is_held_by_another_program(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// Windows removes a RunOnce entry as it runs it, so each new runner adds it again.
pub fn set_sign_in_entry(wanted: bool) -> Result<()> {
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
