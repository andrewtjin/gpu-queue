use crate::queue::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn a_job_ended_by_a_signal_has_the_exit_code_a_shell_gives_it() {
    let queue = Queue::new();
    let output = queue.job("a", FREE, &["sh", "-c", "kill -9 $$"]).finished();
    assert_eq!(output.status.code(), Some(137));
}

/// Starts processes that lose every sign of belonging to the job: a cleared environment or a title of their
/// own, their own session, a parent that is gone. Each counts up and locks a file.
const STRAYS: &str = "
stray = f'import sys; sys.path.insert(0, \"{os.getcwd()}\"); from job import *; '
ways = {
    'child': ['\"$@\"'],
    'session': ['exec setsid \"$@\"'],
    'orphan': ['\"$@\" &'],
    'daemon': ['setsid \"$@\" &'],
}
def scatter():
    for name, [way] in ways.items():
        command = [sys.executable, '-c', stray + f'hold(\"lock-{name}\"); count_up(\"count-{name}\")']
        subprocess.Popen(['/bin/sh', '-c', way, 'sh', *command], env={})
    for name in ways:
        wait_for(f'count-{name}')
def rename():
    import ctypes
    fields = open('/proc/self/stat').read().rsplit(')', 1)[1].split()
    start, end = int(fields[47]), int(fields[48])
    ctypes.memset(start, 0, end - start)
    assert not open('/proc/self/environ', 'rb').read().strip(b'\\0')
";
const WAYS: [&str; 4] = ["child", "session", "orphan", "daemon"];

fn with_strays(script: &str) -> String {
    format!("{STRAYS}\n{script}")
}

fn living_strays(queue: &Queue) -> Vec<&'static str> {
    let is_alive = |way: &&str| queue.is_locked(&format!("lock-{way}"));
    WAYS.into_iter().filter(is_alive).collect()
}

#[test]
fn processes_without_any_sign_of_the_job_freeze_and_die_with_it() {
    let queue = Queue::new();
    let script = with_strays("scatter(); add('ready', 'x'); time.sleep(60)");
    let client = queue.start("a", "running", &script);
    queue.wait_for_file("ready");
    queue.ok(&["pause"]);
    let counts = || WAYS.map(|way| queue.read(&format!("count-{way}")));
    let frozen = counts();
    sleep(Duration::from_secs(1));
    assert_eq!(counts(), frozen);
    queue.ok(&["resume"]);
    wait_until("all to go on", || {
        counts().iter().zip(&frozen).all(|(now, then)| now != then)
    });
    queue.ok(&["cancel", "1"]);
    assert_eq!(living_strays(&queue), [""; 0]);
    finish(client);
}

#[test]
fn processes_without_any_sign_of_the_job_die_when_it_ends() {
    let queue = Queue::new();
    let output = queue.run("a", &with_strays("scatter(); sys.exit(3)")).finished();
    assert_eq!(output.status.code(), Some(3), "{}", text(&output));
    assert_eq!(living_strays(&queue), [""; 0]);
}

#[test]
fn a_renamed_job_and_its_strays_are_dead_before_it_starts_again() {
    let queue = Queue::new();
    let script = with_strays(
        "hold()
if START == '1': rename(); scatter(); add('ready', 'x'); time.sleep(60)
for name in ways: hold(f'lock-{name}')",
    );
    let client = queue.run("a", &script).spawn().unwrap();
    queue.wait_for_file("ready");
    queue.kill_runner();
    let output = finish(client);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[test]
fn a_job_dies_with_its_runner_even_if_no_command_follows() {
    let queue = Queue::new();
    let mut client = queue.start("a", "running", "hold(); add('ready', 'x'); time.sleep(60)");
    queue.wait_for_file("ready");
    client.kill().unwrap();
    client.wait().unwrap();
    queue.kill_runner();
    wait_until("the job to be dead", || !queue.is_locked("busy"));
}

#[test]
fn a_job_that_a_sign_out_or_a_shutdown_stops_goes_on_later_without_a_mark_against_it() {
    let queue = Queue::new();
    let script = with_strays(
        "hold()
print('start', START, flush=True)
if START == '1': scatter(); add('ready', 'x'); time.sleep(60)",
    );
    let mut client = queue.start("a", "running", &script);
    queue.wait_for_file("ready");
    client.kill().unwrap();
    client.wait().unwrap();
    sleep(Duration::from_millis(700));
    let runner = queue.runner();
    // systemd signals all processes at the same moment.
    let ended = Command::new("pkill").args(["-TERM", "-s", &runner]).status().unwrap();
    assert!(ended.success());
    wait_until("the runner to end", || !queue.is_locked("runner.lock"));
    let state = queue.read("state.json");
    assert!(
        state.contains("\"Waiting\"") && state.contains("\"interruptions\": 0"),
        "{state}"
    );
    assert!(!queue.is_locked("busy"));
    assert_eq!(living_strays(&queue), [""; 0]);
    assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(0));
    let log = queue.read("1.log");
    assert!(log.starts_with("start 1") && log.ends_with("start 2"), "{log}");
}

#[test]
fn the_runner_does_not_take_over_what_its_first_caller_ignores_or_holds_open() {
    let queue = Queue::new();
    let script = format!(
        "exec 9>held; flock 9; trap '' CHLD; exec '{}' run --name a --mins 1 -- sh -c 'echo x > ready; sleep 60'",
        env!("CARGO_BIN_EXE_gpu")
    );
    let mut outside = Command::new("bash");
    outside
        .args(["-c", &script])
        .current_dir(queue.folder())
        .env("GPU_QUEUE_DIR", queue.folder());
    outside
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut client = outside.spawn().unwrap();
    queue.wait_for_file("ready");
    assert!(queue.is_locked("held"));
    client.kill().unwrap();
    client.wait().unwrap();
    assert!(!queue.is_locked("held"));
    queue.ok(&["cancel", "1"]);
}

#[test]
fn an_unfinished_job_leaves_a_sign_in_entry_that_continues_it() {
    let home = TempDir::new().unwrap();
    let queue = Queue::new();
    let state = home.path().join("state/gpu-queue");
    let program = home.path().join("a $b %c/gpu");
    fs::create_dir(program.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_gpu"), &program).unwrap();
    let gpu = |args: &[&str]| {
        let mut command = queue.command_of(&program, args);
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
    let (path, argument) = start.strip_prefix('"').unwrap().rsplit_once("\" ").unwrap();
    // systemd expands % and leaves $ alone in the path of a program.
    assert_eq!(path.replace("%%", "%"), program.to_str().unwrap());
    assert!(path.contains("$b %%c"));
    let status = Command::new(&program)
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

#[test]
fn jobs_run_where_no_sign_in_entry_can_be_made_and_the_setup_says_so() {
    let home = TempDir::new().unwrap();
    let queue = Queue::new();
    let config = home.path().join("config");
    fs::write(&config, "a file in place of the folder").unwrap();
    let stand_in = home.path().join("nvidia-smi");
    fs::write(&stand_in, format!("#!/bin/sh\necho '{CARD}'\n")).unwrap();
    fs::set_permissions(&stand_in, PermissionsExt::from_mode(0o755)).unwrap();
    let gpu = |args: &[&str]| {
        let mut command = queue.command(args);
        command.env_remove("GPU_QUEUE_DIR").env("XDG_CONFIG_HOME", &config);
        command.env("XDG_STATE_HOME", home.path().join("state"));
        command.finished()
    };
    let setup = gpu(&["setup", "--nvidia-smi", stand_in.to_str().unwrap()]);
    assert!(setup.status.success());
    assert!(
        text(&setup).contains("After a restart, run gpu status"),
        "{}",
        text(&setup)
    );
    let output = gpu(&["run", "--name", "a", "--mins", "1", "--", "echo", "hi"]);
    assert_eq!((text(&output).as_str(), output.status.code()), ("hi", Some(0)));
}

#[test]
fn a_job_whose_keeper_was_killed_too_is_dead_before_it_starts_again() {
    let queue = Queue::new();
    let script = with_strays(
        "hold('own')
if START == '1':
    child(\"hold('child'); add('child-ready', 'x'); time.sleep(60)\")
    wait_for('child-ready')
    rename()
    add('ready', 'x')
    time.sleep(60)
hold('child')",
    );
    let client = queue.run("a", &script).spawn().unwrap();
    queue.wait_for_file("ready");
    sleep(Duration::from_millis(700));
    let runner = queue.runner();
    let keepers = Command::new("pgrep").args(["-P", &runner]).output().unwrap();
    let keepers = text(&keepers);
    assert!(!keepers.is_empty());
    let killed = Command::new("kill")
        .args(["-s", "KILL", &runner])
        .args(keepers.lines())
        .status()
        .unwrap();
    assert!(killed.success());
    let output = finish(client);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[test]
fn an_argument_that_is_not_unicode_is_refused() {
    let argument: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"\xff");
    let refused = Queue::new().run("a", "pass").arg(argument).finished();
    assert_eq!(refused.status.code(), Some(2));
}
