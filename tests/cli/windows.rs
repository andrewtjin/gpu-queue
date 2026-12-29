//! Files that other programs hold, Git Bash, and WSL.

use crate::queue::*;
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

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
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false).share_mode(0);
    let mut file = None;
    wait_until("the queue to let go of the file", || {
        file = options.open(path).ok();
        file.is_some()
    });
    file.unwrap()
}

/// Build machines have no Linux distribution; there the test that asks ends early.
fn has_wsl() -> bool {
    let has_it = Command::new("wsl")
        .args(["-e", "true"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success());
    if !has_it {
        eprintln!("not checked: there is no WSL here");
    }
    has_it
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
        .finished();
    assert_eq!(text(&output).lines().collect::<Vec<_>>(), ["one", "two", "three"]);
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn a_linux_path_that_git_bash_rewrote_is_refused_with_the_remedy() {
    let queue = Queue::new();
    let below_temp = std::env::temp_dir()
        .join("run.sh")
        .display()
        .to_string()
        .replace('\\', "/");
    let below_git = "C:/Program Files/Git/home/me/train.sh";
    let run = |argument: &str, in_git_bash: bool, with_remedy: bool| {
        let mut command = queue.job("a", FREE, &["wsl", "-e", "sh", argument]);
        command.env_remove("MSYSTEM").env_remove("MSYS_NO_PATHCONV");
        if in_git_bash {
            command.env("MSYSTEM", "MINGW64");
        }
        if with_remedy {
            command.env("MSYS_NO_PATHCONV", "1");
        }
        let output = command.finished();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };
    for rewritten in [below_git, "--config=C:/Program Files/Git/home/me/a.yaml", &below_temp] {
        let (code, error) = run(rewritten, true, false);
        assert_eq!(code, Some(2), "{rewritten}: {error}");
        assert!(
            error.contains(rewritten) && error.contains("MSYS_NO_PATHCONV=1"),
            "{error}"
        );
    }
    assert!(!queue.path("1.log").exists());
    // Outside Git Bash a path below the folder for temporary files is the user's own, and so is any path with the remedy.
    for (argument, in_git_bash, with_remedy) in [(below_temp.as_str(), false, false), (below_git, true, true)] {
        let (_, error) = run(argument, in_git_bash, with_remedy);
        assert!(!error.contains("Git Bash"), "{argument}: {error}");
    }
    if has_wsl() {
        let windows_path = ["wsl.exe", "--cd", r"C:\Windows", "-e", "true"];
        assert!(queue.job("a", FREE, &windows_path).finished().status.success());
    }
}

#[test]
fn a_job_whose_log_is_held_by_another_program_waits_and_nothing_runs_beside_it() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let script = "hold(); time.sleep(0.3); add('log', START)";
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
fn a_job_ends_although_an_old_log_cannot_be_deleted() {
    let queue = Queue::new();
    assert!(queue.run("first", "pass").finished().status.success());
    queue.ok(&["pause"]);
    let client = queue.start("late", "waiting", "sys.exit(7)");
    queue.edit_state(|state| {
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
}

#[test]
fn a_failed_write_as_the_queue_empties_does_not_lead_to_two_runners() {
    let queue = Queue::new();
    let first = queue.run("a", "pass").spawn().unwrap();
    wait_until("the first job to finish", || {
        queue.read("state.json").contains("Finished")
    });
    let held = lock_out(&queue.path("state.new"));
    sleep(Duration::from_millis(700));
    drop(held);
    let second = queue.run("b", "add('starts', START); time.sleep(4)").spawn().unwrap();
    assert!(finish(second).status.success());
    assert_eq!(queue.read("starts"), "1");
    finish(first);
}

#[test]
fn a_stopping_pause_is_no_interruption_even_if_a_write_fails() {
    let queue = Queue::new();
    let (client, pause) = queue.kill_by_pause();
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
fn a_job_waits_while_its_saved_environment_is_held() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let client = queue.start("a", "waiting", "sys.exit(7)");
    let held = lock_out(&queue.path("1.env"));
    queue.ok(&["resume"]);
    sleep(Duration::from_secs(2));
    assert!(queue.ok(&["status"]).contains("waiting  a  "));
    drop(held);
    assert_eq!(finish(client).status.code(), Some(7));
}

#[test]
fn linux_processes_of_a_wsl_job_freeze_and_die_with_it() {
    if !has_wsl() {
        return;
    }
    let script = "setsid sh -c 'n=0; while :; do n=$((n+1)); echo $n > count; sleep 0.05; done' & wait";
    // With WSL_UTF8 set, wsl lists the distributions in another encoding.
    for utf8 in ["", "1"] {
        let queue = Queue::new();
        let client = queue
            .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
            .env("WSL_UTF8", utf8)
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
}

#[test]
fn linux_processes_of_an_interrupted_job_are_dead_before_it_starts_again() {
    if !has_wsl() {
        return;
    }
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
fn a_wsl_job_sees_its_own_gpus_and_what_its_environment_shares() {
    if !has_wsl() {
        return;
    }
    let show = "echo ${CUDA_VISIBLE_DEVICES-unset} $GPU_QUEUE_START $OTHER";
    let two = ["0, GPU-a, 9000, 8000, 0, Busy GPU", "1, GPU-b, 0, 8000, 0, Test GPU"];
    for (cards, seen) in [(&[CARD][..], "unset 1 kept"), (&two, "1 1 kept")] {
        let free: Vec<String> = cards.iter().map(|card| card.replace("9000", "0")).collect();
        let queue = Queue::with_cards(&free.iter().map(String::as_str).collect::<Vec<_>>());
        queue.set_cards(cards);
        for (name, shared) in [
            ("WSLENV", "CUDA_VISIBLE_DEVICES:OTHER"),
            ("Wslenv", "OTHER:CUDA_VISIBLE_DEVICES/u"),
        ] {
            let mut job = queue.command(&["run", "--name", "w", "--mins", "1", "--", "wsl", "-e", "sh", "-c", show]);
            job.env_remove("WSLENV").env(name, shared);
            job.env("OTHER", "kept").env("Cuda_Visible_Devices", "-1");
            assert_eq!(text(&job.finished()), seen);
        }
    }
}

#[test]
fn a_wsl_job_keeps_the_output_of_both_streams_and_of_its_earlier_starts() {
    if !has_wsl() {
        return;
    }
    let queue = Queue::new();
    let script = "for i in $(seq 200); do echo out$GPU_QUEUE_START-$i; echo err$GPU_QUEUE_START-$i >&2; done; echo x >> starts; [ $GPU_QUEUE_START = 2 ] || sleep 60";
    let client = queue
        .job("w", FREE, &["wsl", "-e", "sh", "-c", script])
        .spawn()
        .unwrap();
    queue.stop_and_resume_after("starts");
    assert_output_of_two_starts(&finish(client));
}

#[test]
fn a_pause_does_not_end_a_step_of_a_wsl_script_with_job_control() {
    if has_wsl() {
        assert_pause_keeps_job_control(&["wsl", "-e", "bash"]);
    }
}
