use crate::queue::*;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::{Child, Command, Stdio};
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

/// A process and everything below it.
fn family(id: &str) -> Vec<String> {
    let children = Command::new("pgrep").args(["-P", id]).output().unwrap();
    let mut all = vec![id.to_string()];
    all.extend(text(&children).lines().flat_map(family));
    all
}

fn sign_out(queue: &Queue, mut client: Child) {
    client.kill().unwrap();
    client.wait().unwrap();
    sleep(Duration::from_millis(700));
    // systemd signals all processes at the same moment.
    let ended = Command::new("kill")
        .arg("-TERM")
        .args(family(&queue.runner()))
        .status()
        .unwrap();
    assert!(ended.success());
    wait_until("the runner to end", || !queue.is_locked("runner.lock"));
    let state = queue.read("state.json");
    assert!(
        state.contains("\"Waiting\"") && state.contains("\"interruptions\": 0"),
        "{state}"
    );
}

#[test]
fn a_job_has_time_to_save_at_a_sign_out_and_is_not_done_because_it_left_cleanly() {
    let [program, option, script] = python(
        "import signal
def save(*_): time.sleep(1.5); add('saved', 'x'); sys.exit(0)
if START == '1': signal.signal(signal.SIGTERM, save); add('ready', 'x'); time.sleep(60)
print('start', START)",
    );
    let direct = [program.as_str(), &option, &script];
    // The shell dies of the signal at once.
    let in_a_script = ["sh", "-c", "python3 -c \"$0\"; echo done", &script];
    for command in [&direct[..], &in_a_script] {
        let queue = Queue::new();
        let client = queue.job("a", FREE, command).spawn().unwrap();
        queue.wait_for_file("ready");
        sign_out(&queue, client);
        assert_eq!(queue.read("saved"), "x", "{command:?}");
        assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(0));
        assert!(queue.read("1.log").contains("start 2"));
    }
}

#[test]
fn a_pause_does_not_end_a_step_of_a_script_with_job_control() {
    assert_pause_keeps_job_control(&["bash"]);
}

#[test]
fn a_job_that_signals_its_parent_disturbs_nothing() {
    let queue = Queue::new();
    let script = "kill -USR1 $PPID; kill -ALRM $PPID; exit 5";
    let output = queue.job("a", FREE, &["sh", "-c", script]).finished();
    assert_eq!(output.status.code(), Some(5));
    let script = "kill -STOP $PPID; echo x > ready; sleep 60";
    let client = queue.job("b", FREE, &["sh", "-c", script]).spawn().unwrap();
    queue.wait_for_file("ready");
    queue.ok(&["cancel", "2"]);
    assert_eq!(finish(client).status.code(), Some(130));
}

#[test]
fn a_folder_that_cannot_be_written_is_named() {
    let queue = Queue::new();
    let set_mode = |mode| fs::set_permissions(queue.folder(), PermissionsExt::from_mode(mode)).unwrap();
    queue.ok(&["pause"]);
    set_mode(0o500);
    let refused = [queue.gpu(&["resume"]), queue.run("a", "pass").finished()];
    set_mode(0o700);
    let folder = queue.folder().to_str().unwrap();
    for output in refused {
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(folder), "{error}");
    }
}

#[test]
fn a_job_that_a_sign_out_or_a_shutdown_stops_goes_on_later_without_a_mark_against_it() {
    let queue = Queue::new();
    let script = with_strays(
        "hold()
print('start', START, flush=True)
if START == '1': scatter(); add('ready', 'x'); time.sleep(60)",
    );
    let client = queue.start("a", "running", &script);
    queue.wait_for_file("ready");
    sign_out(&queue, client);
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

/// A home folder of its own, for a queue in the default folder.
struct Home(TempDir);

impl Home {
    fn new() -> Home {
        let home = Home(TempDir::new().unwrap());
        let stand_in = home.0.path().join("nvidia-smi");
        fs::write(&stand_in, format!("#!/bin/sh\necho '{CARD}'\n")).unwrap();
        fs::set_permissions(&stand_in, PermissionsExt::from_mode(0o755)).unwrap();
        home
    }

    fn setup(&self, queue: &Queue) -> String {
        let setup = self.gpu(queue, &["setup"]).env("PATH", self.0.path()).finished();
        assert!(setup.status.success());
        text(&setup)
    }

    fn gpu(&self, queue: &Queue, args: &[&str]) -> Command {
        let mut command = queue.command(args);
        command.env_remove("GPU_QUEUE_DIR");
        command.env("XDG_CONFIG_HOME", self.0.path().join("config"));
        command.env("XDG_STATE_HOME", self.0.path().join("state"));
        command
    }
}

#[test]
fn jobs_run_where_no_sign_in_entry_can_be_made_and_the_setup_says_so() {
    let (home, queue) = (Home::new(), Queue::new());
    fs::write(home.0.path().join("config"), "a file in place of the folder").unwrap();
    let setup = home.setup(&queue);
    assert!(setup.contains("After a restart, run gpu status"), "{setup}");
    let output = home
        .gpu(&queue, &["run", "--name", "a", "--mins", "1", "--", "echo", "hi"])
        .finished();
    assert_eq!((text(&output).as_str(), output.status.code()), ("hi", Some(0)));
}

#[test]
fn the_runner_ends_although_its_sign_in_entry_cannot_be_removed() {
    let (home, queue) = (Home::new(), Queue::new());
    home.setup(&queue);
    let client = home
        .gpu(&queue, &["run", "--name", "a", "--mins", "1", "--"])
        .args(python("add('ready', 'x'); wait_for('go')"))
        .spawn()
        .unwrap();
    queue.wait_for_file("ready");
    let wants = home.0.path().join("config/systemd/user/default.target.wants");
    fs::set_permissions(&wants, PermissionsExt::from_mode(0o500)).unwrap();
    fs::write(queue.path("go"), "").unwrap();
    let output = finish(client);
    let claim = fs::File::open(home.0.path().join("state/gpu-queue/runner.lock")).unwrap();
    let has_ended = (0..60).any(|_| {
        sleep(Duration::from_millis(50));
        claim.try_lock().is_ok()
    });
    fs::set_permissions(&wants, PermissionsExt::from_mode(0o700)).unwrap();
    assert!(output.status.success() && has_ended);
}

#[test]
fn a_queue_that_is_reset_while_a_job_runs_leaves_the_next_job_alone() {
    let (home, queue) = (Home::new(), Queue::new());
    home.setup(&queue);
    let run = |script: &str| {
        let mut command = home.gpu(&queue, &["run", "--name", "a", "--mins", "1", "--"]);
        command.args(python(script));
        command
    };
    let old = run("hold(); add('ready', 'x'); time.sleep(60)").spawn().unwrap();
    queue.wait_for_file("ready");
    let state = home.0.path().join("state/gpu-queue");
    wait_until("the folder to be deleted", || fs::remove_dir_all(&state).is_ok());
    home.setup(&queue);
    let new = run("time.sleep(3); print('new ran')").finished();
    assert_eq!((text(&new).as_str(), new.status.code()), ("new ran", Some(0)));
    assert!(!queue.is_locked("busy"));
    finish(old);
}

#[test]
fn the_runner_and_its_job_end_when_their_folder_is_deleted() {
    let (home, queue) = (Home::new(), Queue::new());
    home.setup(&queue);
    let mut client = home
        .gpu(&queue, &["run", "--name", "a", "--mins", "1", "--"])
        .args(python("hold(); add('ready', 'x'); time.sleep(60)"))
        .spawn()
        .unwrap();
    queue.wait_for_file("ready");
    client.kill().unwrap();
    client.wait().unwrap();
    let state = home.0.path().join("state/gpu-queue");
    let claim = fs::File::open(state.join("runner.lock")).unwrap();
    fs::remove_dir_all(&state).unwrap();
    wait_until("the runner to end", || claim.try_lock().is_ok());
    wait_until("the job to end", || !queue.is_locked("busy"));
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
fn a_job_has_the_umask_and_the_limits_of_the_command_that_queued_it() {
    let queue = Queue::new();
    // The runner comes from this command, which has other settings.
    let first = queue.start("a", "running", "wait_for('go')");
    let script = format!(
        "umask 027; ulimit -n 333; exec '{}' run --name b --mins 1 -- sh -c 'umask; ulimit -n; env | grep -c GPU_QUEUE'",
        env!("CARGO_BIN_EXE_gpu")
    );
    let second = queue
        .command_of(std::path::Path::new("sh"), &["-c", &script])
        .spawn()
        .unwrap();
    queue.wait_for_status("waiting  b  ");
    fs::write(queue.path("go"), "").unwrap();
    assert!(finish(first).status.success());
    // The job sees the queue's folder, its own mark and the number of its start, and nothing more of the queue.
    assert_eq!(text(&finish(second)), "0027\n333\n3");
}

#[test]
fn an_argument_that_is_not_unicode_is_refused() {
    let argument: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"\xff");
    let refused = Queue::new().run("a", "pass").arg(argument).finished();
    assert_eq!(refused.status.code(), Some(2));
}

#[test]
fn a_folder_that_other_users_can_reach_is_refused() {
    let queue = Queue::new();
    let set_mode = |mode| fs::set_permissions(queue.folder(), PermissionsExt::from_mode(mode)).unwrap();
    for open in [0o777, 0o750] {
        set_mode(open);
        let refused = queue.run("a", "pass").finished();
        set_mode(0o700);
        let error = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(125), "{open:o}: {error}");
        assert!(error.contains("chmod 700"), "{error}");
    }
    assert!(!queue.path("1.log").exists());
    assert!(queue.run("a", "pass").finished().status.success());
    let me = queue.folder().metadata().unwrap().uid();
    if fs::metadata("/root").is_ok_and(|about| about.uid() != me) {
        let refused = queue.command(&["status"]).env("GPU_QUEUE_DIR", "/root").finished();
        let error = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(125));
        assert!(error.contains("another user"), "{error}");
    }
}

#[test]
fn a_saved_environment_is_not_written_through_a_link() {
    let queue = Queue::new();
    fs::write(queue.path("mine"), "kept").unwrap();
    symlink(queue.path("mine"), queue.path("1.env")).unwrap();
    let refused = queue.run("a", "pass").finished();
    assert_eq!(refused.status.code(), Some(125));
    assert_eq!(queue.read("mine"), "kept");
}

#[test]
fn a_program_whose_path_would_add_lines_to_the_sign_in_entry_gets_none() {
    let (home, queue) = (Home::new(), Queue::new());
    let folder = home.0.path().join("a\nExecStart=true\n#");
    fs::create_dir(&folder).unwrap();
    let program = folder.join("gpu");
    fs::copy(env!("CARGO_BIN_EXE_gpu"), &program).unwrap();
    let mut setup = queue.command_of(&program, &["setup"]);
    setup.env_remove("GPU_QUEUE_DIR").env("PATH", home.0.path());
    setup.env("XDG_CONFIG_HOME", home.0.path().join("config"));
    setup.env("XDG_STATE_HOME", home.0.path().join("state"));
    let said = text(&setup.finished());
    assert!(said.contains("After a restart, run gpu status"), "{said}");
}

#[test]
fn a_folder_name_that_would_steer_a_terminal_is_not_printed_as_it_is() {
    let queue = Queue::new();
    let folder = queue.path("a\u{1b}[2Jb");
    fs::create_dir(&folder).unwrap();
    assert!(queue.run("a", "pass").current_dir(&folder).finished().status.success());
    let status = queue.ok(&["status"]);
    assert!(status.contains("a?[2Jb") && !status.contains('\u{1b}'), "{status:?}");
}
