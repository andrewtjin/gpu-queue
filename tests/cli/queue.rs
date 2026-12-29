use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const LONGEST_WAIT: Duration = Duration::from_secs(40);
pub const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };
pub const CARD: &str = "0, GPU-a, 100, 8000, 0, Test GPU";
/// Memory limits: more than any card has, and less than any card uses.
pub const FREE: &str = "4000000";
pub const NEVER_FREE: &str = "1";

pub struct Queue(TempDir);

impl Queue {
    pub fn new() -> Queue {
        Queue::with_cards(&[CARD])
    }

    pub fn with_cards(cards: &[&str]) -> Queue {
        let queue = Queue(TempDir::new().unwrap());
        // gpu takes no folder that other users can open.
        #[cfg(unix)]
        fs::set_permissions(queue.folder(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        queue.set_cards(cards);
        fs::write(queue.path("job.py"), include_str!("job.py")).unwrap();
        fs::write(
            queue.path("nvidia-smi.cmd"),
            "@if exist \"%GPU_QUEUE_DIR%\\hang\" ping -n 20 127.0.0.1 >nul\r\n@type \"%GPU_QUEUE_DIR%\\cards.csv\"\r\n\
             @if exist \"%GPU_QUEUE_DIR%\\slow\" (echo x>\"%GPU_QUEUE_DIR%\\asked\" & ping -n 3 127.0.0.1 >nul)\r\n",
        )
        .unwrap();
        fs::write(
            queue.path("nvidia-smi.sh"),
            "#!/bin/sh\n[ -e \"$GPU_QUEUE_DIR/hang\" ] && sleep 20\ncat \"$GPU_QUEUE_DIR/cards.csv\"\n\
             if [ -e \"$GPU_QUEUE_DIR/slow\" ]; then echo x > \"$GPU_QUEUE_DIR/asked\"; sleep 2; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            queue.path("nvidia-smi.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let output = queue.setup(&[]).finished();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        queue
    }

    pub fn setup(&self, args: &[&str]) -> Command {
        let stand_in = self.path(if cfg!(windows) {
            "nvidia-smi.cmd"
        } else {
            "nvidia-smi.sh"
        });
        let mut command = self.command(&["setup", "--nvidia-smi", stand_in.to_str().unwrap()]);
        command.args(args);
        command
    }

    /// What nvidia-smi says from now on.
    pub fn set_cards(&self, cards: &[&str]) {
        fs::write(self.path("cards.new"), cards.join("\n") + "\n").unwrap();
        wait_until("cards.csv to be replaceable", || {
            fs::rename(self.path("cards.new"), self.path("cards.csv")).is_ok()
        });
    }

    pub fn folder(&self) -> &Path {
        self.0.path()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.folder().join(name)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        self.command_of(Path::new(env!("CARGO_BIN_EXE_gpu")), args)
    }

    pub fn command_of(&self, program: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.args(args).current_dir(self.folder());
        command.env("GPU_QUEUE_DIR", self.folder());
        command.env("PYTHONPATH", self.folder());
        for name in [
            "GPU_QUEUE_JOB",
            "CLAUDE_CODE_SESSION_ID",
            "CUDA_VISIBLE_DEVICES",
            "CUDA_DEVICE_ORDER",
        ] {
            command.env_remove(name);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub fn gpu(&self, args: &[&str]) -> Output {
        self.command(args).finished()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.gpu(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        text(&output)
    }

    pub fn job(&self, name: &str, limit: &str, command: &[&str]) -> Command {
        let mut args = vec!["run", "--name", name, "--mins", "5", "--max-used-mib", limit, "--"];
        args.extend(command);
        self.command(&args)
    }

    /// A job that runs a Python script with the functions of job.py.
    pub fn run(&self, name: &str, script: &str) -> Command {
        let mut command = self.command(&["run", "--name", name, "--mins", "5", "--"]);
        command.args(python(script));
        command
    }

    /// Starts a job and returns once the queue shows it in `state`.
    pub fn start(&self, name: &str, state: &str, script: &str) -> Child {
        let child = self.run(name, script).spawn().unwrap();
        self.wait_for_status(&format!("{state}  {name}  "));
        child
    }

    pub fn wait_for_status(&self, part: &str) {
        wait_until(part, || self.ok(&["status"]).contains(part));
    }

    pub fn kill_runner(&self) {
        // Two commands may have started one each; the spare gives up after half a second.
        sleep(Duration::from_millis(700));
        assert!(kill_command(&self.runner()).output().unwrap().status.success());
    }

    /// The process id of the runner that works, or worked last.
    pub fn runner(&self) -> String {
        let state: serde_json::Value = serde_json::from_str(&self.read("state.json")).unwrap();
        state["runner_pid"].to_string()
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    pub fn wait_for_file(&self, name: &str) {
        wait_until(name, || !self.read(name).is_empty());
    }

    /// Whether a living process holds the lock on this file.
    pub fn is_locked(&self, name: &str) -> bool {
        File::options()
            .write(true)
            .open(self.path(name))
            .is_ok_and(|file| file.try_lock().is_err())
    }

    pub fn edit_state(&self, change: impl FnOnce(&mut serde_json::Value)) {
        let mut state = serde_json::from_str(&self.read("state.json")).unwrap();
        change(&mut state);
        // Replaced whole, as the queue does it, because a client may be reading it.
        fs::write(self.path("edited"), state.to_string()).unwrap();
        fs::rename(self.path("edited"), self.path("state.json")).unwrap();
    }

    /// Starts a job, asks for a stopping pause, and returns once the job is dead but the pause may still be under way.
    pub fn kill_by_pause(&self) -> (Child, Child) {
        let client = self.start("a", "running", "hold(); add('starts', 'x'); time.sleep(60)");
        self.wait_for_file("starts");
        let pause = self.command(&["pause", "--stop"]).spawn().unwrap();
        while self.is_locked("busy") {
            sleep(Duration::from_millis(2));
        }
        (client, pause)
    }

    pub fn stop_and_resume_after(&self, file: &str) {
        self.wait_for_file(file);
        self.ok(&["pause", "--stop"]);
        self.ok(&["resume"]);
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
        while start.elapsed() < Duration::from_secs(10) && self.is_locked("runner.lock") {
            sleep(Duration::from_millis(50));
        }
    }
}

pub fn python(script: &str) -> [String; 3] {
    [PYTHON.into(), "-c".into(), format!("from job import *\n{script}")]
}

pub fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .replace("\r\n", "\n")
        .trim()
        .to_string()
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < LONGEST_WAIT, "timed out waiting for {what}");
        sleep(Duration::from_millis(50));
    }
}

pub fn wait_for_message(client: &mut Child, message: &str) {
    let mut errors = client.stderr.take().unwrap();
    let wanted = message.to_string();
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut seen = String::new();
        let mut chunk = [0; 256];
        while !seen.contains(&wanted) {
            match errors.read(&mut chunk) {
                Ok(length @ 1..) => seen += &String::from_utf8_lossy(&chunk[..length]),
                _ => break,
            }
        }
        let _ = send.send((errors, seen));
    });
    let Ok((errors, seen)) = receive.recv_timeout(LONGEST_WAIT) else {
        client.kill().unwrap();
        panic!("the client did not say {message}");
    };
    assert!(
        seen.contains(message),
        "the client ended without saying {message}: {seen}"
    );
    client.stderr = Some(errors);
}

pub trait Finish {
    /// Like output(), but fails if the command does not end.
    fn finished(&mut self) -> Output;
}

impl Finish for Command {
    fn finished(&mut self) -> Output {
        finish(self.spawn().unwrap())
    }
}

pub fn finish(child: Child) -> Output {
    finish_in_time(child).expect("the command did not end in time")
}

fn finish_in_time(child: Child) -> Option<Output> {
    let pid = child.id().to_string();
    let (send, receive) = mpsc::channel();
    thread::spawn(move || send.send(child.wait_with_output().unwrap()));
    let output = receive.recv_timeout(LONGEST_WAIT).ok();
    if output.is_none() {
        kill_command(&pid).output().unwrap();
    }
    output
}

fn kill_command(pid: &str) -> Command {
    let (program, args) = if cfg!(windows) {
        ("taskkill", ["/F", "/PID", pid])
    } else {
        ("kill", ["-s", "KILL", pid])
    };
    let mut command = Command::new(program);
    command.args(args);
    command
}

/// Ends a client as a closed terminal or a stopped tool call does.
pub fn end_with_children(client: &mut Child) {
    let id = client.id().to_string();
    if cfg!(windows) {
        Command::new("taskkill")
            .args(["/T", "/F", "/PID", &id])
            .output()
            .unwrap();
    } else {
        Command::new("pkill").args(["-KILL", "-P", &id]).output().unwrap();
        client.kill().unwrap();
    }
    client.wait().unwrap();
}

#[cfg(windows)]
pub fn only_the_user_can_read(_: &Path) -> bool {
    false
}

#[cfg(unix)]
pub fn only_the_user_can_read(path: &Path) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&path.metadata().unwrap().permissions()) & 0o077 == 0
}

/// Each start printed out1-1, err1-1, out1-2 and so on up to 200, with the number of the start first.
pub fn assert_output_of_two_starts(output: &Output) {
    let output = text(output);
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

/// A shell with job control takes a step that stops for one that has ended, and starts the next beside it.
pub fn assert_pause_keeps_job_control(bash: &[&str]) {
    let queue = Queue::new();
    // With many processes, a wrong order leaves the shell time to look before the step has gone on.
    let script = "set -m
for i in $(seq 100); do sleep 100 & done
sh -c 'n=0; while [ ! -e go ]; do n=$((n+1)); echo $n > count; sleep 0.02; done'
echo x > second";
    let client = queue.job("a", FREE, &[bash, &["-c", script]].concat()).spawn().unwrap();
    queue.wait_for_file("count");
    for round in 1..=8 {
        queue.ok(&["pause"]);
        queue.ok(&["resume"]);
        sleep(Duration::from_millis(100));
        assert!(!queue.path("second").exists(), "round {round}");
    }
    fs::write(queue.path("go"), "").unwrap();
    assert_eq!(finish(client).status.code(), Some(0));
    assert_eq!(queue.read("second"), "x");
}
