//! Drives the real binary against the real nvidia-smi, in a private queue folder.
//! A memory limit no card reaches means "free"; a limit of 0 means "never free".

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FREE: &str = "4000000";
const NEVER_FREE: &str = "0";

fn gpu(queue: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gpu"));
    command
        .env("GPU_QUEUE_DIR", queue)
        .env_remove("GPU_QUEUE_HELD")
        .current_dir(queue);
    command
}

fn run(queue: &Path, name: &str, limit: &str, script: &str) -> Command {
    let mut command = gpu(queue);
    command.args([
        "run",
        "--name",
        name,
        "--mins",
        "5",
        "--max-used-mib",
        limit,
        "--",
    ]);
    command.args(["powershell", "-NoProfile", "-Command", script]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

fn status(queue: &Path) -> String {
    text(&gpu(queue).arg("status").output().unwrap())
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out waiting until {what}"
        );
        sleep(Duration::from_millis(50));
    }
}

fn start_and_see(queue: &Path, name: &str, state: &str, limit: &str, script: &str) -> Child {
    let child = run(queue, name, limit, script).spawn().unwrap();
    let line = format!("{state}  {name}  ");
    wait_until(&line, || status(queue).contains(&line));
    child
}

#[test]
fn passes_through_output_and_exit_code() {
    let queue = TempDir::new().unwrap();
    let output = run(queue.path(), "a", FREE, "'hello'; exit 7")
        .output()
        .unwrap();
    assert_eq!(text(&output).trim(), "hello");
    assert_eq!(output.status.code(), Some(7));
    assert!(status(queue.path()).contains("queue: empty"));
}

#[test]
fn jobs_run_one_at_a_time_in_order() {
    let queue = TempDir::new().unwrap();
    let log = "Add-Content log.txt \"start NAME\"; Start-Sleep -Milliseconds 700; Add-Content log.txt \"end NAME\"";
    let first = start_and_see(
        queue.path(),
        "j0",
        "running",
        FREE,
        &format!(
            "while (!(Test-Path go)) {{ Start-Sleep -Milliseconds 50 }}; {}",
            log.replace("NAME", "j0")
        ),
    );
    let mut jobs = vec![first];
    for name in ["j1", "j2", "j3"] {
        jobs.push(start_and_see(
            queue.path(),
            name,
            "waiting",
            FREE,
            &log.replace("NAME", name),
        ));
    }
    std::fs::write(queue.path().join("go"), "").unwrap();
    for mut job in jobs {
        assert!(job.wait().unwrap().success());
    }
    let expected: String = (0..4)
        .map(|i| format!("start j{i}\r\nend j{i}\r\n"))
        .collect();
    assert_eq!(
        std::fs::read_to_string(queue.path().join("log.txt")).unwrap(),
        expected
    );
}

#[test]
fn simultaneous_joins_never_overlap() {
    let queue = TempDir::new().unwrap();
    let script = "New-Item -ItemType Directory busy -ErrorAction Stop | Out-Null; Start-Sleep -Milliseconds 100; Remove-Item busy";
    let jobs: Vec<_> = (0..8)
        .map(|i| {
            run(queue.path(), &format!("j{i}"), FREE, script)
                .spawn()
                .unwrap()
        })
        .collect();
    for job in jobs {
        let output = job.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn killing_the_runner_kills_its_job_and_frees_the_queue() {
    let queue = TempDir::new().unwrap();
    let script = "$p = Start-Process powershell '-NoProfile -Command Start-Sleep 60' -PassThru -WindowStyle Hidden; Set-Content pids.tmp \"$PID $($p.Id)\"; Rename-Item pids.tmp pids; Start-Sleep 60";
    let mut first = start_and_see(queue.path(), "first", "running", FREE, script);
    let pids = queue.path().join("pids");
    wait_until("the job wrote its pids", || pids.exists());
    let second = start_and_see(queue.path(), "second", "waiting", FREE, "'ran'");
    first.kill().unwrap();
    first.wait().unwrap();
    assert_eq!(text(&second.wait_with_output().unwrap()).trim(), "ran");
    let pids = std::fs::read_to_string(pids)
        .unwrap()
        .trim()
        .replace(' ', ",");
    wait_until("the job and its child are dead", || {
        let alive = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("@(Get-Process -Id {pids} -ErrorAction SilentlyContinue).Count"),
            ])
            .output()
            .unwrap();
        text(&alive).trim() == "0"
    });
}

#[test]
fn a_killed_waiter_leaves_the_queue() {
    let queue = TempDir::new().unwrap();
    let mut waiter = start_and_see(queue.path(), "waiter", "waiting", NEVER_FREE, "'ran'");
    waiter.kill().unwrap();
    waiter.wait().unwrap();
    assert!(status(queue.path()).contains("queue: empty"));
}

#[test]
fn does_not_start_while_gpu_memory_is_in_use() {
    let queue = TempDir::new().unwrap();
    let mut job = start_and_see(
        queue.path(),
        "blocked",
        "waiting",
        NEVER_FREE,
        "Set-Content ran 1",
    );
    sleep(Duration::from_secs(3));
    assert!(job.try_wait().unwrap().is_none());
    assert!(!queue.path().join("ran").exists());
    job.kill().unwrap();
}

#[test]
fn a_ticket_left_by_a_power_cut_is_ignored() {
    let queue = TempDir::new().unwrap();
    std::fs::write(queue.path().join("1.ticket"), "old\n5\n1\nC:\\\n").unwrap();
    assert!(
        run(queue.path(), "new", FREE, "exit 0")
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn only_the_job_sees_a_hidden_gpu() {
    let queue = TempDir::new().unwrap();
    let show = "\"[$env:CUDA_VISIBLE_DEVICES]\"";
    let hidden = run(queue.path(), "a", FREE, show)
        .env("CUDA_VISIBLE_DEVICES", "-1")
        .output()
        .unwrap();
    assert_eq!(text(&hidden).trim(), "[]");
    let chosen = run(queue.path(), "a", FREE, show)
        .env("CUDA_VISIBLE_DEVICES", "0")
        .output()
        .unwrap();
    assert_eq!(text(&chosen).trim(), "[0]");
}

#[test]
fn a_nested_run_does_not_wait_for_its_parent() {
    let queue = TempDir::new().unwrap();
    let nested = format!(
        "& '{}' run --name inner --mins 1 -- cmd /c 'exit 5'; exit $LASTEXITCODE",
        env!("CARGO_BIN_EXE_gpu")
    );
    let mut outer = run(queue.path(), "outer", FREE, &nested).spawn().unwrap();
    let mut code = None;
    wait_until("the nested run ends", || {
        code = outer.try_wait().unwrap();
        code.is_some()
    });
    assert_eq!(code.unwrap().code(), Some(5));
}

#[test]
fn bad_usage_and_missing_programs_are_reported() {
    let queue = TempDir::new().unwrap();
    for args in [
        &["run", "--mins", "5", "--", "cmd"][..],
        &["run", "--name", "a", "--", "cmd"],
        &["run", "--name", "a", "--mins", "x", "--", "cmd"],
        &["run", "--name", "a\nb", "--mins", "5", "--", "cmd"],
        &["run", "--name", "a", "--mins", "5", "--"],
        &["run", "--name", "a", "--mins", "5", "cmd"],
        &["nonsense"],
    ] {
        assert_eq!(
            gpu(queue.path()).args(args).output().unwrap().status.code(),
            Some(2),
            "{args:?}"
        );
    }
    let missing = gpu(queue.path())
        .args([
            "run",
            "--name",
            "a",
            "--mins",
            "5",
            "--max-used-mib",
            FREE,
            "--",
            "no-such-program",
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no-such-program"));
}

#[test]
fn every_simultaneous_join_gets_its_own_place() {
    let queue = TempDir::new().unwrap();
    let mut jobs: Vec<_> = (0..30)
        .map(|i| {
            run(queue.path(), &format!("j{i}"), NEVER_FREE, "exit 0")
                .spawn()
                .unwrap()
        })
        .collect();
    wait_until("all 30 jobs are waiting", || {
        assert!(jobs.iter_mut().all(|job| job.try_wait().unwrap().is_none()));
        status(queue.path()).matches("waiting  ").count() == 30
    });
    for mut job in jobs {
        job.kill().unwrap();
        job.wait().unwrap();
    }
}
