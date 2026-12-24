//! Drives the real binary against the real nvidia-smi, each test in its own queue folder.
//! A memory limit no card reaches means "free"; a limit of 0 means "never free".

use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const LONGEST_WAIT: Duration = Duration::from_secs(40);
const FREE: &str = "4000000";
const NEVER_FREE: &str = "0";
const COUNT_UP: &str =
    "$n = 0; while ($true) { $n++; Set-Content count \"$env:GPU_QUEUE_START $n\"; Start-Sleep -Milliseconds 50 }";

/// Keeps a file open that nothing else can open until the job is dead. Windows soon gives a dead process's id to another.
const HOLD_BUSY: &str = "$f = [IO.File]::Open(\"$PWD\\busy\", 'Create', 'Write', 'None')";

struct Queue(TempDir);

impl Queue {
    fn new() -> Queue {
        Queue(TempDir::new().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gpu"));
        command.args(args).current_dir(self.0.path());
        command.env("GPU_QUEUE_DIR", self.0.path());
        command.env_remove("GPU_QUEUE_JOB").env_remove("CLAUDE_CODE_SESSION_ID");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn gpu(&self, args: &[&str]) -> Output {
        finish(self.command(args).spawn().unwrap())
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.gpu(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        text(&output)
    }

    fn job(&self, name: &str, limit: &str, command: &[&str]) -> Command {
        let mut args = vec!["run", "--name", name, "--mins", "5", "--max-used-mib", limit, "--"];
        args.extend(command);
        self.command(&args)
    }

    fn run(&self, name: &str, script: &str) -> Command {
        self.job(name, FREE, &["powershell", "-NoProfile", "-Command", script])
    }

    /// Starts a job and returns once the queue shows it in `state`.
    fn start(&self, name: &str, state: &str, script: &str) -> Child {
        let child = self.run(name, script).spawn().unwrap();
        self.wait_for_status(&format!("{state}  {name}  "));
        child
    }

    fn wait_for_status(&self, part: &str) {
        wait_until(part, || self.ok(&["status"]).contains(part));
    }

    fn runner_pid(&self) -> Option<String> {
        self.ok(&["status"])
            .lines()
            .find_map(|line| line.strip_prefix("runner: pid ").map(String::from))
    }

    fn kill_runner(&self) {
        let pid = self.runner_pid().unwrap();
        assert!(
            Command::new("taskkill")
                .args(["/F", "/PID", &pid])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    /// Whether the job that ran `HOLD_BUSY` is alive.
    fn is_busy(&self) -> bool {
        assert!(self.path("busy").exists());
        fs::File::open(self.path("busy")).is_err()
    }

    fn wait_for_file(&self, name: &str) {
        wait_until(name, || !self.read(name).is_empty());
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let gpu = |args: &[&str]| finish_in_time(self.command(args).spawn().unwrap());
        gpu(&["resume"]);
        for id in 1..=40 {
            if !self.path(&format!("{id}.log")).exists() {
                break;
            }
            gpu(&["cancel", &id.to_string()]);
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10)
            && gpu(&["status"]).is_some_and(|status| text(&status).contains("runner: "))
        {
            sleep(Duration::from_millis(50));
        }
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < LONGEST_WAIT, "timed out waiting for {what}");
        sleep(Duration::from_millis(50));
    }
}

fn alive(pid: &str) -> bool {
    let list = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .unwrap();
    text(&list).split_whitespace().any(|word| word == pid)
}

fn wait_for_message(client: &mut Child, message: &str) {
    let mut errors = client.stderr.take().unwrap();
    let mut seen = String::new();
    while !seen.contains(message) {
        let mut chunk = [0; 256];
        let length = errors.read(&mut chunk).unwrap();
        assert!(length > 0, "the client ended without saying {message}: {seen}");
        seen += &String::from_utf8_lossy(&chunk[..length]);
    }
    client.stderr = Some(errors);
}

fn finish(child: Child) -> Output {
    finish_in_time(child).expect("the command did not end in time")
}

fn finish_in_time(child: Child) -> Option<Output> {
    let pid = child.id().to_string();
    let (send, receive) = mpsc::channel();
    thread::spawn(move || send.send(child.wait_with_output().unwrap()));
    let output = receive.recv_timeout(LONGEST_WAIT).ok();
    if output.is_none() {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output().unwrap();
    }
    output
}

#[test]
fn passes_through_output_and_exit_code() {
    let queue = Queue::new();
    let output = queue
        .run("a", "'hello'; [Console]::Error.WriteLine('oops'); exit 7")
        .output()
        .unwrap();
    assert_eq!(text(&output).lines().collect::<Vec<_>>(), ["hello", "oops"]);
    assert_eq!(output.status.code(), Some(7));
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("queue: empty") && status.contains("finished  a  exit code 7"),
        "{status}"
    );
}

#[test]
fn jobs_run_one_at_a_time_in_order_and_first_moves_one_up() {
    let queue = Queue::new();
    let log = |name| {
        format!("Add-Content log \"start {name}\"; Start-Sleep -Milliseconds 300; Add-Content log \"end {name}\"")
    };
    let hold = format!(
        "while (!(Test-Path go)) {{ Start-Sleep -Milliseconds 50 }}; {}",
        log("j1")
    );
    let mut jobs = vec![queue.start("j1", "running", &hold)];
    for name in ["j2", "j3", "j4"] {
        jobs.push(queue.start(name, "waiting", &log(name)));
    }
    queue.ok(&["first", "4"]);
    assert_eq!(queue.gpu(&["first", "1"]).status.code(), Some(125));
    let status = queue.ok(&["status"]);
    let order: Vec<_> = status
        .lines()
        .filter_map(|l| l.split_whitespace().find(|w| w.starts_with('j')))
        .collect();
    assert_eq!(order, ["j1", "j4", "j2", "j3"], "{status}");
    fs::write(queue.path("go"), "").unwrap();
    for job in jobs {
        assert!(finish(job).status.success());
    }
    let expected: Vec<String> = [1, 4, 2, 3]
        .iter()
        .flat_map(|i| [format!("start j{i}"), format!("end j{i}")])
        .collect();
    assert_eq!(queue.read("log").lines().collect::<Vec<_>>(), expected);
}

#[test]
fn simultaneous_jobs_never_overlap() {
    let queue = Queue::new();
    let script = "New-Item -ItemType Directory busy -ErrorAction Stop | Out-Null; Start-Sleep -Milliseconds 100; Remove-Item busy";
    let jobs: Vec<_> = (0..6)
        .map(|i| queue.run(&format!("j{i}"), script).spawn().unwrap())
        .collect();
    for job in jobs {
        let output = finish(job);
        assert!(output.status.success(), "{}", text(&output));
    }
}

#[test]
fn every_simultaneous_submission_gets_its_own_place() {
    let queue = Queue::new();
    let jobs: Vec<_> = (0..20)
        .map(|i| queue.job(&format!("j{i}"), NEVER_FREE, &["cmd"]).spawn().unwrap())
        .collect();
    wait_until("20 waiting jobs", || {
        queue.ok(&["status"]).matches("waiting  ").count() == 20
    });
    for mut job in jobs {
        job.kill().unwrap();
        job.wait().unwrap();
    }
}

#[test]
fn a_job_outlives_the_command_that_queued_it_and_can_be_followed_again() {
    let queue = Queue::new();
    let mut client = queue.start(
        "a",
        "running",
        "while (!(Test-Path go)) { Start-Sleep -Milliseconds 50 }; \"start $env:GPU_QUEUE_START\"; exit 4",
    );
    Command::new("taskkill")
        .args(["/T", "/F", "/PID", &client.id().to_string()])
        .output()
        .unwrap();
    client.wait().unwrap();
    let again = queue.command(&["wait", "1"]).spawn().unwrap();
    sleep(Duration::from_secs(1));
    fs::write(queue.path("go"), "").unwrap();
    let output = finish(again);
    assert_eq!((text(&output).as_str(), output.status.code()), ("start 1", Some(4)));
    assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(4));
}

#[test]
fn an_interrupted_job_dies_whole_and_starts_again_with_its_environment() {
    let queue = Queue::new();
    let script = "if ($env:GPU_QUEUE_START -eq '1') { $p = Start-Process powershell '-NoProfile -Command Start-Sleep 60' -PassThru -WindowStyle Hidden; Set-Content pids \"$PID $($p.Id)\"; Start-Sleep 60 }; \"start $env:GPU_QUEUE_START $env:MY_TOKEN $(Split-Path -Leaf (Get-Location))\"";
    let folder = queue.path("work");
    fs::create_dir(&folder).unwrap();
    let client = queue
        .run("a", script)
        .env("MY_TOKEN", "sesame-4711")
        .current_dir(&folder)
        .spawn()
        .unwrap();
    queue.wait_for_file("work/pids");
    for file in fs::read_dir(queue.0.path())
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|p| p.is_file())
    {
        let bytes = fs::read(&file).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("sesame"),
            "{} holds the token",
            file.display()
        );
    }
    queue.kill_runner();
    let output = finish(client);
    assert_eq!(text(&output).lines().last(), Some("start 2 sesame-4711 work"));
    for pid in queue.read("work/pids").split(' ') {
        wait_until("the first start to be dead", || !alive(pid));
    }
}

#[test]
fn a_job_that_keeps_being_interrupted_is_given_up() {
    let queue = Queue::new();
    let client = queue.start("a", "running", COUNT_UP);
    for start in 1..=5 {
        wait_until("the next start", || {
            queue.read("count").starts_with(&format!("{start} "))
        });
        queue.kill_runner();
    }
    let output = finish(client);
    assert_eq!(output.status.code(), Some(125));
    assert!(text(&output).contains("given up after 5 interruptions"));
}

#[test]
fn pause_freezes_the_job_and_resume_continues_it() {
    let queue = Queue::new();
    let client = queue.start("a", "running", COUNT_UP);
    queue.wait_for_file("count");
    let waiting = queue.start("b", "waiting", "'b ran'");
    assert!(queue.ok(&["pause"]).contains("job 1 (a) is frozen"));
    let frozen = queue.read("count");
    sleep(Duration::from_secs(1));
    assert_eq!(queue.read("count"), frozen);
    assert!(queue.ok(&["status"]).contains("frozen  a  "));
    queue.ok(&["resume"]);
    let number = |count: &str| count.strip_prefix("1 ").and_then(|n| n.parse::<u32>().ok());
    wait_until("the count to go on", || number(&queue.read("count")) > number(&frozen));
    queue.ok(&["cancel", "1"]);
    assert_eq!(finish(client).status.code(), Some(130));
    assert_eq!(text(&finish(waiting)), "b ran");
}

#[test]
fn a_stopping_pause_kills_the_job_and_a_rushed_one_can_go_before_it() {
    let queue = Queue::new();
    let long = queue.start(
        "long",
        "running",
        &format!("{HOLD_BUSY}; if ($env:GPU_QUEUE_START -eq '1') {{ {COUNT_UP} }}; Add-Content log long"),
    );
    queue.wait_for_file("count");
    let rushed = queue.start("rushed", "waiting", "Add-Content log rushed");
    queue.ok(&["pause"]);
    assert!(queue.is_busy());
    queue.ok(&["pause", "--stop"]);
    assert!(!queue.is_busy());
    queue.ok(&["first", "2"]);
    sleep(Duration::from_secs(1));
    assert!(!queue.path("log").exists());
    queue.ok(&["resume"]);
    assert!(finish(rushed).status.success() && finish(long).status.success());
    assert_eq!(queue.read("log").lines().collect::<Vec<_>>(), ["rushed", "long"]);
}

#[test]
fn only_the_session_that_queued_a_job_or_the_user_cancels_it() {
    let queue = Queue::new();
    let as_session = |name: &str, args: &[&str]| {
        queue
            .command(args)
            .env("CLAUDE_CODE_SESSION_ID", name)
            .output()
            .unwrap()
    };
    let mut clients = vec![queue.start("user", "running", "Start-Sleep 60")];
    for name in ["mine", "mine-too"] {
        clients.push(
            queue
                .run(name, "exit 0")
                .env("CLAUDE_CODE_SESSION_ID", "one")
                .spawn()
                .unwrap(),
        );
        queue.wait_for_status(&format!("waiting  {name}  "));
    }
    for id in ["1", "2"] {
        let refused = as_session("two", &["cancel", id]);
        assert_eq!(refused.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("Ask the user"));
    }
    assert!(as_session("one", &["cancel", "2"]).status.success());
    queue.ok(&["cancel", "3"]);
    queue.ok(&["cancel", "1"]);
    for client in clients {
        let output = finish(client);
        assert_eq!(output.status.code(), Some(130));
        assert!(text(&output).contains("gpu: cancelled"));
    }
}

#[test]
fn processes_left_behind_are_killed_when_the_job_ends() {
    let queue = Queue::new();
    let script = "(Start-Process powershell '-NoProfile -Command Start-Sleep 60' -PassThru -WindowStyle Hidden).Id";
    let pid = text(&queue.run("a", script).output().unwrap());
    wait_until("the leftover to be dead", || !alive(&pid));
}

#[test]
fn linux_processes_of_a_wsl_job_freeze_and_die_with_it() {
    let queue = Queue::new();
    let script = "setsid sh -c 'n=0; while :; do n=$((n+1)); echo $n > count; sleep 0.05; done' & wait";
    let client = queue
        .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
        .spawn()
        .unwrap();
    queue.wait_for_file("count");
    let still = || {
        let before = queue.read("count");
        sleep(Duration::from_secs(1));
        before == queue.read("count")
    };
    assert!(!still());
    queue.ok(&["pause"]);
    assert!(still());
    queue.ok(&["resume"]);
    assert!(!still());
    queue.ok(&["cancel", "1"]);
    assert!(still());
    assert_eq!(finish(client).status.code(), Some(130));
}

#[test]
fn does_not_start_while_gpu_memory_is_in_use() {
    let queue = Queue::new();
    let mut client = queue
        .job("blocked", NEVER_FREE, &["cmd", "/c", "echo x> ran"])
        .spawn()
        .unwrap();
    queue.wait_for_status("waiting  blocked  ");
    sleep(Duration::from_secs(5));
    assert!(client.try_wait().unwrap().is_none() && !queue.path("ran").exists());
    queue.ok(&["cancel", "1"]);
    client.wait().unwrap();
}

#[test]
fn only_the_job_sees_a_hidden_gpu() {
    let queue = Queue::new();
    let show = "\"[$env:CUDA_VISIBLE_DEVICES]\"";
    for (outside, inside) in [("-1", "[]"), ("0", "[0]")] {
        let output = queue
            .run("a", show)
            .env("CUDA_VISIBLE_DEVICES", outside)
            .output()
            .unwrap();
        assert_eq!(text(&output), inside);
    }
}

#[test]
fn a_nested_run_does_not_wait_for_its_parent() {
    let queue = Queue::new();
    let nested = format!(
        "& '{}' run --name inner --mins 1 -- cmd /c 'exit 5'; exit $LASTEXITCODE",
        env!("CARGO_BIN_EXE_gpu")
    );
    let mut outer = queue.run("outer", &nested).spawn().unwrap();
    let mut code = None;
    wait_until("the nested run to end", || {
        code = outer.try_wait().unwrap();
        code.is_some()
    });
    assert_eq!(code.unwrap().code(), Some(5));
}

#[test]
fn finds_a_program_relative_to_the_folder_it_was_queued_from() {
    let queue = Queue::new();
    let folder = queue.path("work");
    fs::create_dir(&folder).unwrap();
    fs::copy(Path::new(r"C:\Windows\System32\whoami.exe"), folder.join("local.exe")).unwrap();
    let output = queue
        .job("a", FREE, &[r".\local.exe"])
        .current_dir(&folder)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
}

#[test]
fn bad_usage_and_missing_programs_are_reported() {
    let queue = Queue::new();
    for args in [
        &["run", "--mins", "5", "--", "cmd"][..],
        &["run", "--name", "a", "--", "cmd"],
        &["run", "--name", "a", "--mins", "x", "--", "cmd"],
        &["run", "--name", "a\nb", "--mins", "5", "--", "cmd"],
        &["run", "--name", "a", "--mins", "5", "--"],
        &["run", "--name", "a", "--mins", "5", "cmd"],
        &["first", "1", "--dry-run"],
        &["pause", "--help"],
        &["cancel", "x"],
        &["nonsense"],
    ] {
        assert_eq!(queue.gpu(args).status.code(), Some(2), "{args:?}");
    }
    let missing = queue.job("a", FREE, &["no-such-program"]).output().unwrap();
    assert_eq!(missing.status.code(), Some(125));
    assert!(text(&missing).contains("cannot start no-such-program"));
    assert_eq!(queue.gpu(&["wait", "99"]).status.code(), Some(125));
}

#[test]
fn a_command_that_starts_the_runner_returns_while_the_job_goes_on() {
    let queue = Queue::new();
    let mut client = queue.start("a", "running", "Start-Sleep 60");
    client.kill().unwrap();
    client.wait().unwrap();
    queue.kill_runner();
    queue.ok(&["status"]);
    queue.wait_for_status("running  a  ");
}

#[test]
fn cancelling_after_the_runner_died_does_not_start_the_job_again() {
    let queue = Queue::new();
    let mut client = queue.start("a", "running", "Add-Content starts x; Start-Sleep 20");
    queue.wait_for_file("starts");
    client.kill().unwrap();
    client.wait().unwrap();
    queue.kill_runner();
    queue.ok(&["cancel", "1"]);
    assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(130));
    assert_eq!(queue.read("starts"), "x");
}

#[test]
fn output_of_git_bash_programs_is_kept() {
    let queue = Queue::new();
    let bash = r"C:\Program Files\Git\usr\bin\bash.exe";
    let output = queue
        .job(
            "a",
            FREE,
            &[bash, "-c", "echo one; echo two >&2; /usr/bin/echo three; exit 3"],
        )
        .output()
        .unwrap();
    assert_eq!(text(&output).lines().collect::<Vec<_>>(), ["one", "two", "three"]);
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn time_spent_frozen_does_not_count_as_run_time() {
    let queue = Queue::new();
    let running = queue.start("a", "running", "Start-Sleep 60");
    let waiting = queue.start("b", "waiting", "exit 0");
    queue.ok(&["pause"]);
    assert!(
        queue
            .ok(&["status"])
            .contains("waiting  b  ~5 min, starts after gpu resume")
    );
    edit_state(&queue, |state| {
        let phase = &mut state["jobs"][0]["phase"]["Running"];
        let started = phase["since"].as_u64().unwrap();
        phase["since"] = (started - 600).into();
        phase["frozen_at"] = (started - 530).into();
    });
    assert!(queue.ok(&["status"]).contains("frozen  a  1 of ~5 min"));
    queue.ok(&["resume"]);
    assert!(queue.ok(&["status"]).contains("running  a  1 of ~5 min"));
    queue.ok(&["cancel", "1"]);
    assert_eq!(finish(running).status.code(), Some(130));
    assert!(finish(waiting).status.success());
}

#[test]
fn a_missing_folder_is_named_as_the_reason() {
    let queue = Queue::new();
    let folder = queue.path("gone");
    fs::create_dir(&folder).unwrap();
    queue.ok(&["pause"]);
    let mut client = queue.run("a", "exit 0").current_dir(&folder).spawn().unwrap();
    queue.wait_for_status("waiting  a  ");
    client.kill().unwrap();
    client.wait().unwrap();
    wait_until("the folder to be deletable", || fs::remove_dir(&folder).is_ok());
    queue.ok(&["resume"]);
    assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(125));
    let log = queue.read("1.log");
    assert!(log.contains("cannot enter") && log.contains("gone"), "{log}");
}

#[test]
fn linux_processes_of_an_interrupted_job_are_dead_before_it_starts_again() {
    let queue = Queue::new();
    let script = "echo x >> starts; if [ $GPU_QUEUE_START = 1 ]; then setsid sh -c 'n=0; while :; do n=$((n+1)); echo $n > count; sleep 0.05; done' & wait; fi; a=$(cat count); sleep 1; [ $a = $(cat count) ]";
    let client = queue
        .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
        .spawn()
        .unwrap();
    queue.wait_for_file("count");
    queue.kill_runner();
    assert_eq!(finish(client).status.code(), Some(0));
    assert_eq!(queue.read("starts").lines().count(), 2);
}

#[test]
fn a_wsl_job_sees_a_gpu_that_is_hidden_from_wsl_too() {
    let queue = Queue::new();
    let show = "echo ${CUDA_VISIBLE_DEVICES-unset} $OTHER";
    for shared in ["CUDA_VISIBLE_DEVICES:OTHER", "OTHER:CUDA_VISIBLE_DEVICES/u"] {
        let mut job = queue.job("w", FREE, &["wsl", "-e", "sh", "-c", show]);
        job.env("CUDA_VISIBLE_DEVICES", "-1")
            .env("OTHER", "kept")
            .env("WSLENV", shared);
        assert_eq!(text(&job.output().unwrap()), "unset kept");
    }
}

#[test]
fn a_job_held_back_by_gpu_memory_says_so() {
    let queue = Queue::new();
    let reason = "starts when less than 0 MiB of GPU memory is in use";
    let mut client = queue.job("a", NEVER_FREE, &["cmd"]).spawn().unwrap();
    wait_for_message(&mut client, reason);
    assert!(queue.ok(&["status"]).contains(&format!("waiting  a  ~5 min, {reason}")));
    queue.ok(&["cancel", "1"]);
    finish(client);
}

/// Opens a file the way a program does that lets others only read it.
fn hold(path: &Path) -> fs::File {
    const FILE_SHARE_READ: u32 = 1;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .unwrap()
}

/// Opens a file the way a program does that lets nobody else open it.
fn lock_out(path: &Path) -> fs::File {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
        .unwrap()
}

/// Starts a job, asks for a stopping pause, and returns once the job is dead but the pause may still be under way.
fn kill_by_pause(queue: &Queue) -> (Child, Child) {
    let client = queue.start(
        "a",
        "running",
        &format!("{HOLD_BUSY}; Add-Content starts x; Start-Sleep 60"),
    );
    queue.wait_for_file("starts");
    let pause = queue.command(&["pause", "--stop"]).spawn().unwrap();
    while queue.is_busy() {
        sleep(Duration::from_millis(2));
    }
    (client, pause)
}

fn edit_state(queue: &Queue, change: impl FnOnce(&mut serde_json::Value)) {
    let mut state = serde_json::from_str(&queue.read("state.json")).unwrap();
    change(&mut state);
    // Replaced whole, as the queue does it, because a client may be reading it.
    fs::write(queue.path("edited"), state.to_string()).unwrap();
    fs::rename(queue.path("edited"), queue.path("state.json")).unwrap();
}

#[test]
fn a_job_whose_log_is_held_by_another_program_waits_and_nothing_runs_beside_it() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let script = "New-Item -ItemType Directory busy -ErrorAction Stop | Out-Null; Start-Sleep -Milliseconds 300; Remove-Item busy; Add-Content log $env:GPU_QUEUE_START";
    let jobs = [queue.start("a", "waiting", script), queue.start("b", "waiting", script)];
    let held = hold(&queue.path("1.log"));
    queue.ok(&["resume"]);
    sleep(Duration::from_secs(3));
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("waiting  a  ") && status.contains("waiting  b  "),
        "{status}"
    );
    drop(held);
    for job in jobs {
        assert!(finish(job).status.success());
    }
    assert_eq!(queue.read("log").lines().collect::<Vec<_>>(), ["1", "1"]);
}

#[test]
fn a_job_whose_log_was_deleted_still_starts_stops_and_cancels() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let mut client = queue.start("a", "waiting", COUNT_UP);
    // By then it has the log open.
    wait_for_message(&mut client, "gpu: waiting");
    fs::remove_file(queue.path("1.log")).unwrap();
    queue.ok(&["resume"]);
    wait_until("start 1", || queue.read("count").starts_with("1 "));
    fs::remove_file(queue.path("1.log")).unwrap();
    queue.ok(&["pause", "--stop"]);
    assert!(queue.ok(&["status"]).contains("waiting  a  "));
    queue.ok(&["resume"]);
    wait_until("start 2", || queue.read("count").starts_with("2 "));
    fs::remove_file(queue.path("1.log")).unwrap();
    queue.ok(&["cancel", "1"]);
    assert_eq!(finish(client).status.code(), Some(130));
}

#[test]
fn a_job_from_a_deleted_queue_is_stopped_and_does_not_end_a_new_one() {
    let queue = Queue::new();
    let old = queue.start(
        "old",
        "running",
        &format!("{HOLD_BUSY}; Set-Content started x; Start-Sleep 60"),
    );
    queue.wait_for_file("started");
    assert!(queue.is_busy());
    fs::remove_file(queue.path("state.json")).unwrap();
    let new = queue.run("new", "Start-Sleep 2; 'new ran'; exit 7").output().unwrap();
    assert_eq!((text(&new).as_str(), new.status.code()), ("new ran", Some(7)));
    assert!(!queue.is_busy());
    finish(old);
}

#[test]
fn a_job_that_ends_after_a_hundred_later_ones_keeps_its_exit_code() {
    let queue = Queue::new();
    assert!(queue.run("first", "exit 0").output().unwrap().status.success());
    queue.ok(&["pause"]);
    let client = queue.start("late", "waiting", "exit 7");
    edit_state(&queue, |state| {
        for id in 3..=102 {
            let mut job = state["jobs"][0].clone();
            job["id"] = id.into();
            state["jobs"].as_array_mut().unwrap().push(job);
        }
        state["last_id"] = 102.into();
    });
    let _held = hold(&queue.path("1.log"));
    queue.ok(&["resume"]);
    assert_eq!(finish(client).status.code(), Some(7));
    assert_eq!(queue.gpu(&["wait", "2"]).status.code(), Some(7));
}

#[test]
fn piped_input_is_refused_and_a_job_reads_end_of_input() {
    let queue = Queue::new();
    let mut client = queue
        .job("a", FREE, &["python", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    sleep(Duration::from_millis(100));
    client.stdin.take().unwrap().write_all(b"print(1)").unwrap();
    let output = finish(client);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("put it in a file"));
    fs::write(queue.path("input"), "print(1)").unwrap();
    let from_file = queue
        .job("a", FREE, &["python", "-"])
        .stdin(fs::File::open(queue.path("input")).unwrap())
        .output();
    assert_eq!(from_file.unwrap().status.code(), Some(2));
    let script = "import sys; print(sys.stdin.isatty(), repr(sys.stdin.read()))";
    let empty = queue.job("a", FREE, &["python", "-c", script]).output().unwrap();
    assert_eq!(text(&empty), "False ''");
}

#[test]
fn a_reader_that_leaves_early_changes_nothing() {
    let queue = Queue::new();
    let mut client = queue.run("a", "'x'; Start-Sleep 1; 'y'; exit 7").spawn().unwrap();
    drop((client.stdout.take(), client.stderr.take()));
    assert_eq!(client.wait().unwrap().code(), Some(7));
    let mut pause = queue.command(&["pause"]).spawn().unwrap();
    drop(pause.stdout.take());
    assert!(pause.wait().unwrap().success());
}

#[test]
fn a_job_marked_running_without_a_process_is_started_again() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let jobs = [
        queue.start("a", "waiting", "\"start $env:GPU_QUEUE_START\""),
        queue.start("b", "waiting", "exit 0"),
    ];
    edit_state(&queue, |state| {
        state["jobs"][0]["phase"] = serde_json::json!({"Running": {"since": 1, "frozen_at": null, "cancel": false}});
    });
    queue.ok(&["resume"]);
    let [a, b] = jobs.map(finish);
    assert_eq!(
        (text(&a).as_str(), a.status.code(), b.status.code()),
        ("start 1", Some(0), Some(0))
    );
}

#[test]
fn a_failed_write_as_the_queue_empties_does_not_lead_to_two_runners() {
    let queue = Queue::new();
    let first = queue.run("a", "exit 0").spawn().unwrap();
    wait_until("the first job to finish", || {
        queue.read("state.json").contains("Finished")
    });
    let held = lock_out(&queue.path("state.new"));
    sleep(Duration::from_millis(700));
    drop(held);
    let second = queue
        .run("b", "Add-Content starts $env:GPU_QUEUE_START; Start-Sleep 4")
        .spawn()
        .unwrap();
    assert!(finish(second).status.success());
    assert_eq!(queue.read("starts"), "1");
    finish(first);
}

#[test]
fn a_cancel_during_a_stopping_pause_is_kept() {
    let queue = Queue::new();
    let (client, pause) = kill_by_pause(&queue);
    queue.ok(&["cancel", "1"]);
    assert!(finish(pause).status.success());
    queue.ok(&["resume"]);
    assert_eq!(finish(client).status.code(), Some(130));
    assert_eq!(queue.read("starts"), "x");
}

#[test]
fn a_stopping_pause_is_no_interruption_even_if_a_write_fails() {
    let queue = Queue::new();
    let (client, pause) = kill_by_pause(&queue);
    let held = hold(&queue.path("state.json"));
    sleep(Duration::from_millis(1500));
    drop(held);
    assert!(finish(pause).status.success());
    assert!(queue.ok(&["status"]).contains("waiting  a  "));
    assert!(queue.read("state.json").contains("\"interruptions\": 0"));
    queue.ok(&["cancel", "1"]);
    finish(client);
}

#[test]
fn a_job_waits_while_its_saved_environment_is_held_but_not_if_it_is_gone() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let held_back = queue.start("a", "waiting", "exit 7");
    let hopeless = queue.start("b", "waiting", "exit 7");
    fs::remove_file(queue.path("2.env")).unwrap();
    let held = lock_out(&queue.path("1.env"));
    queue.ok(&["resume"]);
    sleep(Duration::from_secs(2));
    assert!(queue.ok(&["status"]).contains("waiting  a  "));
    drop(held);
    assert_eq!(finish(held_back).status.code(), Some(7));
    let hopeless = finish(hopeless);
    assert_eq!(hopeless.status.code(), Some(125));
    assert!(text(&hopeless).contains("saved environment"), "{}", text(&hopeless));
}

#[test]
fn environment_names_are_found_in_any_case() {
    let queue = Queue::new();
    let show = "echo $GPU_QUEUE_START $OTHER ${CUDA_VISIBLE_DEVICES-unset}";
    let mut job = queue.job("w", FREE, &["wsl", "-e", "sh", "-c", show]);
    job.env_remove("WSLENV").env("Wslenv", "OTHER:CUDA_VISIBLE_DEVICES");
    job.env("OTHER", "kept").env("Cuda_Visible_Devices", "-1");
    assert_eq!(text(&job.output().unwrap()), "1 kept unset");
}

#[test]
fn a_wsl_job_freezes_when_wsl_is_set_to_print_utf_8() {
    let queue = Queue::new();
    let script = "n=0; while :; do n=$((n+1)); echo $n > count; sleep 0.05; done";
    let client = queue
        .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
        .env("WSL_UTF8", "1")
        .spawn()
        .unwrap();
    queue.wait_for_file("count");
    queue.ok(&["pause"]);
    let frozen = queue.read("count");
    sleep(Duration::from_secs(1));
    assert_eq!(queue.read("count"), frozen);
    queue.ok(&["cancel", "1"]);
    finish(client);
}

#[test]
fn a_pause_replaced_by_another_command_returns() {
    let queue = Queue::new();
    let client = queue.start("a", "running", "Start-Sleep 60");
    for (mode, replacement) in [("Stop", "resume"), ("Stop", "pause"), ("Freeze", "resume")] {
        let args: &[&str] = if mode == "Stop" {
            &["pause", "--stop"]
        } else {
            &["pause"]
        };
        let pause = queue.command(args).spawn().unwrap();
        while !queue.read("state.json").contains(&format!("\"pause\": \"{mode}\"")) {
            sleep(Duration::from_millis(1));
        }
        queue.ok(&[replacement]);
        let start = Instant::now();
        finish(pause);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{mode} replaced by {replacement}"
        );
        queue.ok(&["resume"]);
        queue.wait_for_status("running  a  ");
    }
    queue.ok(&["cancel", "1"]);
    finish(client);
}

#[test]
fn status_names_no_runner_that_is_gone() {
    let queue = Queue::new();
    assert!(queue.run("a", "exit 0").output().unwrap().status.success());
    wait_until("the runner to end", || queue.runner_pid().is_none());
    edit_state(&queue, |state| state["runner_pid"] = 4.into());
    assert_eq!(queue.runner_pid(), None);
}

#[test]
fn a_wsl_job_keeps_every_line_of_both_streams_and_of_its_earlier_starts() {
    let queue = Queue::new();
    let script = "for i in $(seq 200); do echo out$GPU_QUEUE_START-$i; echo err$GPU_QUEUE_START-$i >&2; done; echo x >> starts; [ $GPU_QUEUE_START = 2 ] || sleep 60";
    let client = queue
        .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
        .spawn()
        .unwrap();
    queue.wait_for_file("starts");
    queue.ok(&["pause", "--stop"]);
    queue.ok(&["resume"]);
    let output = text(&finish(client));
    let expected: String = (1..=2)
        .flat_map(|start| (1..=200).map(move |i| format!("out{start}-{i}\nerr{start}-{i}\n")))
        .collect();
    // WSL may break a line of one stream with one of the other, so only the characters are compared.
    let characters = |text: &str| {
        let mut all: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
        all.sort();
        all
    };
    let notes: String = output.lines().filter(|line| line.starts_with("gpu: ")).collect();
    assert!(
        characters(&output) == characters(&(expected + &notes)),
        "characters are missing or doubled in {output}"
    );
}
