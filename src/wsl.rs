//! Linux processes are not in the job's Windows process tree, so they are found by the
//! marker in their environment.

use std::process::{Command, Stdio};

const SIGNAL_MARKED: &str =
    r#"grep -lsF "$1" /proc/[0-9]*/environ | while IFS=/ read -r _ _ pid _; do kill -"$2" "$pid"; done"#;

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
