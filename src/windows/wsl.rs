//! Linux processes are not in the job's Windows process tree, so they are found by the
//! marker in their environment.

use crate::store::{Environment, take};
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

/// Parents stop before their children and go on after them; a shell with job control that sees a child stop
/// takes it for ended. The ids stand in for the order in which they started.
const SIGNAL_MARKED: &str = r#"
[ "$2" = CONT ] && order=-rn || order=-n
grep -lsF "$1" /proc/[0-9]*/environ | cut -d / -f 3 | sort $order | while read -r pid; do
    kill -"$2" "$pid"
    [ "$2" != STOP ] || grep -q '^State:.T' "/proc/$pid/status" || sleep 0.01
done"#;

/// The argument of a WSL command in which Git Bash took a Linux path for one below its own folder.
pub fn rewritten_by_git_bash(command: &[String]) -> Option<&str> {
    if env::var_os("MSYS_NO_PATHCONV").is_some() {
        return None;
    }
    // Git Bash takes /tmp for this folder. Outside Git Bash a path below it is the user's own.
    let temp = env::var_os("MSYSTEM").map(|_| env::temp_dir());
    let is_wsl = Path::new(&command[0])
        .file_stem()
        .is_some_and(|name| name.eq_ignore_ascii_case("wsl"));
    let is_below_git_bash = |path: &str| {
        let path = Path::new(path);
        let is_below_temp = temp.as_ref().is_some_and(|temp| path.starts_with(temp));
        let is_below_its_folder = path
            .ancestors()
            .any(|folder| folder.join("usr/bin/msys-2.0.dll").is_file());
        path.is_absolute() && (is_below_temp || is_below_its_folder)
    };
    let is_rewritten = |argument: &&str| {
        is_below_git_bash(argument)
            || argument
                .split_once('=')
                .is_some_and(|(_, value)| is_below_git_bash(value))
    };
    command[1..]
        .iter()
        .map(String::as_str)
        .filter(|_| is_wsl)
        .find(is_rewritten)
}

/// Lets WSL see `names`, besides what the job's own WSLENV lists.
pub fn share(environment: &mut Environment, names: &[&str]) {
    let given = take(environment, "WSLENV").unwrap_or_default();
    let mut entries: Vec<&str> = names.to_vec();
    entries.extend(
        given
            .split(':')
            .filter(|entry| !entry.is_empty() && !names.contains(&name(entry))),
    );
    // WSL sets a variable that is listed but missing to empty text; an empty CUDA_VISIBLE_DEVICES hides every GPU.
    entries.retain(|entry| environment.keys().any(|key| key.eq_ignore_ascii_case(name(entry))));
    let entries = entries.join(":");
    environment.insert("WSLENV".into(), entries);
}

/// An entry can have flags after its name, as in NAME/p.
fn name(entry: &str) -> &str {
    entry.split('/').next().unwrap_or(entry)
}

pub fn signal(marker: &str, signal: &str) {
    for distribution in running_distributions() {
        // A distribution that shut down meanwhile has nothing left to signal.
        let _ = Command::new("wsl")
            .args([
                "-d",
                &distribution,
                "-u",
                "root",
                "-e",
                "sh",
                "-c",
                SIGNAL_MARKED,
                "sh",
                marker,
                signal,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn running_distributions() -> Vec<String> {
    let Ok(output) = Command::new("wsl")
        .args(["-l", "--running", "-q"])
        // With it set, the list is not the UTF-16 read below.
        .env_remove("WSL_UTF8")
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let units: Vec<u16> = output
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .collect();
    String::from_utf16_lossy(&units)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}
