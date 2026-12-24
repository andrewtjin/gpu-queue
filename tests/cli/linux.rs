use crate::queue::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn a_job_ended_by_a_signal_has_the_exit_code_a_shell_gives_it() {
    let queue = Queue::new();
    let output = queue.job("a", FREE, &["sh", "-c", "kill -9 $$"]).finished();
    assert_eq!(output.status.code(), Some(137));
}

/// Processes that set their own title or start with a cleared environment do not carry the queue's marker.
/// The first of these is in the job's group, the second in its own session, and the third has lost its parent.
#[test]
fn processes_without_the_marker_freeze_and_die_with_the_job() {
    let queue = Queue::new();
    let script = "for number in range(3):
    command = [sys.executable, '-c', f'import sys; sys.path.insert(0, \"{os.getcwd()}\"); from job import *; hold(\"lock{number}\"); count_up(\"count{number}\")']
    if number == 2: command = ['/bin/sh', '-c', '\"$@\" &', 'sh', *command]
    subprocess.Popen(command, env={}, start_new_session=number == 1)
time.sleep(60)";
    let client = queue.start("a", "running", script);
    let numbers = [0, 1, 2];
    for number in numbers {
        queue.wait_for_file(&format!("count{number}"));
    }
    queue.ok(&["pause"]);
    let counts = || numbers.map(|number| queue.read(&format!("count{number}")));
    let frozen = counts();
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(counts(), frozen);
    queue.ok(&["resume"]);
    wait_until("all to go on", || {
        counts().iter().zip(&frozen).all(|(now, then)| now != then)
    });
    queue.ok(&["cancel", "1"]);
    assert!(numbers.iter().all(|number| !queue.is_locked(&format!("lock{number}"))));
    finish(client);
}

#[test]
fn an_unfinished_job_leaves_a_sign_in_entry_that_continues_it() {
    let home = TempDir::new().unwrap();
    let queue = Queue::new();
    let state = home.path().join("state/gpu-queue");
    let gpu = |args: &[&str]| {
        let mut command = queue.command(args);
        command.env("XDG_STATE_HOME", home.path().join("state"));
        command.env("XDG_CONFIG_HOME", home.path().join("config"));
        // The stand-in for nvidia-smi reads its cards from this folder, which the queue must not use.
        command.env_remove("GPU_QUEUE_DIR");
        command
    };
    let stand_in = home.path().join("nvidia-smi");
    fs::write(&stand_in, format!("#!/bin/sh\necho '{CARD}'\n")).unwrap();
    fs::set_permissions(&stand_in, PermissionsExt::from_mode(0o755)).unwrap();
    let setup = gpu(&["setup"]).env("PATH", home.path()).finished();
    assert!(setup.status.success(), "{}", String::from_utf8_lossy(&setup.stderr));
    assert_eq!(state.metadata().unwrap().permissions().mode() & 0o077, 0);

    let link = home
        .path()
        .join("config/systemd/user/default.target.wants/gpu-queue.service");
    let script = "add('starts', START)\nif START == '1': time.sleep(60)";
    let mut client = gpu(&["run", "--name", "a", "--mins", "1", "--"])
        .args(python(script))
        .spawn()
        .unwrap();
    queue.wait_for_file("starts");
    let unit = fs::read_to_string(&link).unwrap();
    client.kill().unwrap();
    client.wait().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(state.join("state.json")).unwrap()).unwrap();
    let runner = saved["runner_pid"].to_string();
    Command::new("kill").args(["-s", "KILL", &runner]).status().unwrap();

    // What systemd does with the entry at the next sign-in, here without a shell's environment.
    let start = unit.lines().find_map(|line| line.strip_prefix("ExecStart=")).unwrap();
    let (program, argument) = start.strip_prefix('"').unwrap().rsplit_once("\" ").unwrap();
    assert_eq!(program, env!("CARGO_BIN_EXE_gpu"));
    let status = Command::new(program)
        .arg(argument)
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(queue.read("starts").lines().collect::<Vec<_>>(), ["1", "2"]);
    assert!(!link.exists() && link.symlink_metadata().is_err());
}
