//! Linux processes are not in the job's Windows process tree, so they are found by the
//! marker in their environment.

use crate::store::{Environment, take};
use std::process::{Command, Stdio};

/// Parents stop before their children and go on after them; a shell with job control that sees a child stop
/// takes it for ended. The ids stand in for the order in which they started.
const SIGNAL_MARKED: &str = r#"
[ "$2" = CONT ] && order=-rn || order=-n
grep -lsF "$1" /proc/[0-9]*/environ | cut -d / -f 3 | sort $order | while read -r pid; do
    kill -"$2" "$pid"
    [ "$2" != STOP ] || grep -q '^State:.T' "/proc/$pid/status" || sleep 0.01
done"#;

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
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    String::from_utf16_lossy(&units)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}
