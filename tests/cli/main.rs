//! Drives the real binary, each test in its own queue folder with a stand-in for nvidia-smi
//! that prints the folder's cards.csv, so no test needs or touches a GPU.

#[cfg(target_os = "linux")]
mod linux;
mod queue;
#[cfg(windows)]
mod windows;

use queue::*;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[test]
fn passes_through_output_and_exit_code() {
    let queue = Queue::new();
    let script = "print('hello', flush=True); print('oops', file=sys.stderr); sys.exit(7)";
    let output = queue.run("a", script).finished();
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
    let log = |name| format!("add('log', 'start {name}'); time.sleep(0.2); add('log', 'end {name}')");
    let mut jobs = vec![queue.start("j1", "running", &format!("wait_for('go'); {}", log("j1")))];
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
    let jobs: Vec<_> = (0..6)
        .map(|i| queue.run(&format!("j{i}"), "hold(); time.sleep(0.1)").spawn().unwrap())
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
        .map(|i| queue.job(&format!("j{i}"), NEVER_FREE, &[PYTHON]).spawn().unwrap())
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
    let mut client = queue.start("a", "running", "wait_for('go'); print('start', START); sys.exit(4)");
    end_with_children(&mut client);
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
    // The second start fails if a process of the first still holds a file.
    let script = "hold('own')
if START == '1': child(\"hold('child'); add('ready', 'x'); time.sleep(60)\").wait()
hold('child')
print('start', START, os.environ['MY_TOKEN'], os.path.basename(os.getcwd()))";
    let folder = queue.path("work");
    fs::create_dir(&folder).unwrap();
    let client = queue
        .run("a", script)
        .env("MY_TOKEN", "sesame-4711")
        .current_dir(&folder)
        .spawn()
        .unwrap();
    queue.wait_for_file("work/ready");
    for file in fs::read_dir(queue.folder())
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|p| p.is_file())
    {
        let bytes = fs::read(&file).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("sesame") || only_the_user_can_read(&file),
            "{} shows the token",
            file.display()
        );
    }
    queue.kill_runner();
    let output = finish(client);
    assert_eq!(text(&output).lines().last(), Some("start 2 sesame-4711 work"));
}

#[test]
fn a_job_that_keeps_being_interrupted_is_given_up() {
    let queue = Queue::new();
    let client = queue.start("a", "running", "count_up()");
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
    let script = "child(\"count_up('of-child')\"); count_up()";
    let client = queue.start("a", "running", script);
    queue.wait_for_file("count");
    queue.wait_for_file("of-child");
    let waiting = queue.start("b", "waiting", "print('b ran')");
    assert!(queue.ok(&["pause"]).contains("job 1 (a) is frozen"));
    let counts = || (queue.read("count"), queue.read("of-child"));
    let frozen = counts();
    sleep(Duration::from_secs(1));
    assert_eq!(counts(), frozen);
    assert!(queue.ok(&["status"]).contains("frozen  a  "));
    queue.ok(&["resume"]);
    let number = |count: &str| count.strip_prefix("1 ").and_then(|n| n.parse::<u32>().ok());
    wait_until("both counts to go on", || {
        number(&counts().0) > number(&frozen.0) && number(&counts().1) > number(&frozen.1)
    });
    queue.ok(&["cancel", "1"]);
    assert_eq!(finish(client).status.code(), Some(130));
    assert_eq!(text(&finish(waiting)), "b ran");
}

#[test]
fn a_stopping_pause_kills_the_job_and_a_rushed_one_can_go_before_it() {
    let queue = Queue::new();
    let script = "hold()
if START == '1': count_up()
add('log', 'long')";
    let long = queue.start("long", "running", script);
    queue.wait_for_file("count");
    let rushed = queue.start("rushed", "waiting", "add('log', 'rushed')");
    queue.ok(&["pause"]);
    assert!(queue.is_locked("busy"));
    queue.ok(&["pause", "--stop"]);
    assert!(!queue.is_locked("busy"));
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
    let as_session = |name: &str, args: &[&str]| queue.command(args).env("CLAUDE_CODE_SESSION_ID", name).finished();
    let mut clients = vec![queue.start("user", "running", "time.sleep(60)")];
    for name in ["mine", "mine-too"] {
        clients.push(
            queue
                .run(name, "pass")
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
    let script = "child(\"hold(); add('ready', 'x'); time.sleep(60)\"); wait_for('ready')";
    assert!(queue.run("a", script).finished().status.success());
    assert!(!queue.is_locked("busy"));
}

#[test]
fn a_job_starts_once_its_gpu_has_enough_free_memory_and_says_what_it_waits_for() {
    let queue = Queue::new();
    queue.set_cards(&["0, GPU-a, 2100, 8000, 50, Test GPU"]);
    let mut client = queue.run("a", "pass").spawn().unwrap();
    // 100 MiB were in use during the setup, and the margin is 2000.
    let reason = "starts when less than 2100 MiB of GPU memory is in use";
    wait_for_message(&mut client, reason);
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("GPU 0: 2100 of 8000 MiB used, 50% busy")
            && status.contains(&format!("waiting  a  ~5 min, {reason}")),
        "{status}"
    );
    sleep(Duration::from_secs(3));
    assert!(client.try_wait().unwrap().is_none());
    queue.set_cards(&["0, GPU-a, 2099, 8000, 0, Test GPU"]);
    assert!(finish(client).status.success());
}

#[test]
fn a_job_can_set_its_own_memory_limit() {
    let queue = Queue::new();
    queue.set_cards(&["0, GPU-a, 5000, 8000, 0, Test GPU"]);
    assert!(queue.job("a", "5001", &[PYTHON, "-c", ""]).finished().status.success());
    let mut client = queue.job("b", "5000", &[PYTHON, "-c", ""]).spawn().unwrap();
    wait_for_message(&mut client, "starts when less than 5000 MiB");
    sleep(Duration::from_secs(3));
    assert!(client.try_wait().unwrap().is_none());
}

#[test]
fn nothing_is_queued_before_the_setup() {
    let queue = Queue::new();
    fs::remove_file(queue.path("devices.json")).unwrap();
    let refused = queue.run("a", "pass").finished();
    assert_eq!(refused.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("run gpu setup"));
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("run gpu setup") && status.contains("queue: empty"),
        "{status}"
    );
}

#[test]
fn setup_explains_what_it_cannot_register() {
    let queue = Queue::new();
    let refusal = |command: &mut Command| {
        let output = command.finished();
        assert_eq!(output.status.code(), Some(125));
        String::from_utf8_lossy(&output.stderr).to_string()
    };
    let missing = refusal(queue.command(&["setup"]).env("PATH", queue.folder()));
    assert!(missing.contains("nvidia-smi is not on PATH"), "{missing}");
    let unknown = refusal(&mut queue.setup(&["--only", "3"]));
    assert!(unknown.contains("no GPU 3"), "{unknown}");
    queue.set_cards(&["0, GPU-a, 4100, 8000, 90, Test GPU"]);
    let busy = refusal(&mut queue.setup(&[]));
    assert!(
        busy.contains("GPU 0 has 4100 of 8000 MiB in use") && busy.contains("--max-used-mib"),
        "{busy}"
    );
    let chosen = queue.setup(&["--max-used-mib", "5000"]).finished();
    assert!(chosen.status.success() && !text(&chosen).contains("in use right now"));
    assert!(queue.run("a", "pass").finished().status.success());
    queue.set_cards(&["NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver."]);
    let failed = refusal(&mut queue.setup(&[]));
    assert!(failed.contains("couldn't communicate"), "{failed}");
}

#[test]
fn a_gpu_that_reports_nothing_about_itself_is_shared_out_by_the_queue_alone() {
    for unknown in ["[N/A]", "[Not Supported]"] {
        let queue = Queue::new();
        queue.set_cards(&[&format!("0, GPU-a, {unknown}, {unknown}, {unknown}, Test GPU")]);
        let output = queue.setup(&[]).finished();
        assert!(text(&output).contains("does not report its memory use"));
        let first = queue.start("a", "running", "hold(); wait_for('go')");
        let second = queue.start("b", "waiting", "hold()");
        let status = queue.ok(&["status"]);
        assert!(status.contains("GPU 0: memory use not reported\n"), "{status}");
        fs::write(queue.path("go"), "").unwrap();
        assert!(finish(first).status.success() && finish(second).status.success());
    }
}

#[test]
fn a_gpu_in_an_unknown_state_is_not_used() {
    let queue = Queue::new();
    for broken in [
        "0, GPU-a, [Unknown Error], 8000, [Unknown Error], Test GPU",
        "Unable to determine the device handle for GPU 0000:01:00.0: Unknown Error",
    ] {
        queue.set_cards(&[broken]);
        let mut client = queue.run("a", "pass").spawn().unwrap();
        wait_for_message(&mut client, "first in line");
        sleep(Duration::from_secs(3));
        assert!(client.try_wait().unwrap().is_none(), "{broken}");
        queue.set_cards(&[CARD]);
        assert!(finish(client).status.success());
    }
}

const TWO_CARDS: [&str; 2] = [
    "0, GPU-a, 100, 8000, 0, Test GPU",
    "1, GPU-b, 200, 24000, 0, Other Test GPU",
];
const SHOW_GPUS: &str =
    "print(os.environ.get('CUDA_VISIBLE_DEVICES', 'unset'), os.environ.get('CUDA_DEVICE_ORDER', 'unset'))";

#[test]
fn jobs_on_two_gpus_run_side_by_side_and_none_overtakes_a_job_that_needs_both() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let hold = |name: &str| format!("{SHOW_GPUS}; hold('{name}'); add('log', '{name}'); wait_for('end-{name}')");
    let a = queue.start("a", "running", &hold("a"));
    let b = queue.start("b", "running", &hold("b"));
    wait_until("both to run at once", || queue.is_locked("a") && queue.is_locked("b"));
    let both = queue
        .command(&["run", "--name", "both", "--mins", "7", "--gpus", "2", "--"])
        .args(python(&hold("both")))
        .spawn()
        .unwrap();
    queue.wait_for_status("waiting  both  ");
    let last = queue.start("last", "waiting", &hold("last"));
    let status = queue.ok(&["status"]);
    for part in [
        "running  a  on GPU 0, 0 of ~5 min",
        "running  b  on GPU 1, 0 of ~5 min",
        "waiting  both  ~7 min, starts in ~5 min",
        "waiting  last  ~5 min, starts in ~12 min",
    ] {
        assert!(status.contains(part), "no {part} in {status}");
    }
    let end = |name: &str| fs::write(queue.path(&format!("end-{name}")), "").unwrap();
    end("b");
    assert_eq!(text(&finish(b)), "1 PCI_BUS_ID");
    sleep(Duration::from_secs(3));
    assert_eq!(
        queue.read("log").lines().count(),
        2,
        "one overtook the job that needs both"
    );
    end("a");
    assert_eq!(text(&finish(a)), "0 PCI_BUS_ID");
    end("both");
    assert_eq!(text(&finish(both)), "0,1 PCI_BUS_ID");
    end("last");
    assert_eq!(text(&finish(last)), "0 PCI_BUS_ID");
}

#[test]
fn a_job_that_needs_two_gpus_waits_while_another_program_fills_one() {
    let queue = Queue::with_cards(&TWO_CARDS);
    queue.set_cards(&[TWO_CARDS[0], "1, GPU-b, 20000, 24000, 90, Other Test GPU"]);
    let mut command = queue.command(&["run", "--name", "both", "--mins", "7", "--gpus", "2", "--"]);
    let mut client = command.args(python(SHOW_GPUS)).spawn().unwrap();
    wait_for_message(
        &mut client,
        "starts when 2 of the 2 GPUs run no job and have enough free memory",
    );
    sleep(Duration::from_secs(3));
    assert!(client.try_wait().unwrap().is_none());
    queue.set_cards(&TWO_CARDS);
    assert_eq!(text(&finish(client)), "0,1 PCI_BUS_ID");
}

#[test]
fn a_pause_and_a_dead_runner_affect_the_jobs_on_every_gpu() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let jobs = ["a", "b"].map(|name| queue.start(name, "running", &format!("count_up('{name}')")));
    let counts = || ["a", "b"].map(|name| queue.read(name));
    wait_until("both to count", || counts().iter().all(|count| count.starts_with("1 ")));
    let paused = queue.ok(&["pause"]);
    assert!(paused.contains("job 1 (a) is frozen") && paused.contains("job 2 (b) is frozen"));
    let frozen = counts();
    sleep(Duration::from_secs(1));
    assert_eq!(counts(), frozen);
    queue.kill_runner();
    queue.ok(&["resume"]);
    wait_until("both to start again", || {
        counts().iter().all(|count| count.starts_with("2 "))
    });
    queue.ok(&["cancel", "1"]);
    let b = queue.read("b");
    wait_until("the other job to go on", || queue.read("b") != b);
    queue.ok(&["cancel", "2"]);
    for job in jobs {
        assert_eq!(finish(job).status.code(), Some(130));
    }
}

#[test]
fn only_registered_gpus_are_used_and_a_failed_one_does_not_stop_the_others() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let failed = "Unable to determine the device handle for GPU 0000:01:00.0: Unknown Error";
    queue.set_cards(&[failed, TWO_CARDS[1], "2, GPU-c, 0, 8000, 0, Test GPU"]);
    let output = queue.run("a", SHOW_GPUS).finished();
    assert_eq!(text(&output), "1 PCI_BUS_ID");
    for listed in [&[failed, TWO_CARDS[1]][..], &[TWO_CARDS[1]]] {
        queue.set_cards(listed);
        let output = queue.run("a", SHOW_GPUS).finished();
        assert_eq!(text(&output), "1 PCI_BUS_ID", "only {listed:?} listed");
    }
    queue.set_cards(&[failed, TWO_CARDS[1], "2, GPU-c, 0, 8000, 0, Test GPU"]);
    let setup = text(&queue.setup(&[]).finished());
    assert!(
        setup.contains("registered GPU 1") && setup.contains(failed) && setup.contains("registered GPU 2"),
        "{setup}"
    );
    queue.set_cards(&TWO_CARDS);
    assert!(queue.setup(&["--only", "1"]).finished().status.success());
    let output = queue.run("a", SHOW_GPUS).finished();
    assert_eq!(text(&output), "1 PCI_BUS_ID");
    let mut too_many = queue.command(&["run", "--name", "a", "--mins", "1", "--gpus", "2", "--"]);
    let refused = too_many.args(python("pass")).finished();
    assert_eq!(refused.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("needs 2 GPUs, and gpu setup registered 1"));
}

#[test]
fn only_the_job_sees_a_hidden_gpu() {
    let queue = Queue::new();
    for (outside, inside) in [("-1", "unset unset"), ("", "unset unset"), ("0", "0 unset")] {
        let output = queue
            .run("a", SHOW_GPUS)
            .env("CUDA_VISIBLE_DEVICES", outside)
            .finished();
        assert_eq!(text(&output), inside);
    }
}

#[test]
fn a_nested_run_does_not_wait_for_its_parent() {
    let queue = Queue::new();
    let nested = format!(
        "sys.exit(subprocess.call([r'{}', 'run', '--name', 'inner', '--mins', '1', '--', sys.executable, '-c', 'exit(5)']))",
        env!("CARGO_BIN_EXE_gpu")
    );
    let outer = queue.run("outer", &nested).spawn().unwrap();
    assert_eq!(finish(outer).status.code(), Some(5));
}

#[test]
fn finds_a_program_relative_to_the_folder_it_was_queued_from() {
    let queue = Queue::new();
    let folder = queue.path("work");
    fs::create_dir(&folder).unwrap();
    let (original, local) = if cfg!(windows) {
        (r"C:\Windows\System32\whoami.exe", r".\local.exe")
    } else {
        ("/bin/true", "./local")
    };
    fs::copy(original, folder.join(local)).unwrap();
    let output = queue.job("a", FREE, &[local]).current_dir(&folder).finished();
    assert!(output.status.success(), "{}", text(&output));
}

#[test]
fn bad_usage_and_missing_programs_are_reported() {
    let queue = Queue::new();
    for args in [
        &["run", "--mins", "5", "--", "x"][..],
        &["run", "--name", "a", "--", "x"],
        &["run", "--name", "a", "--mins", "x", "--", "x"],
        &["run", "--name", "a\nb", "--mins", "5", "--", "x"],
        &["run", "--name", "a", "--mins", "5", "--gpus", "0", "--", "x"],
        &["run", "--name", "a", "--mins", "5", "--"],
        &["run", "--name", "a", "--mins", "5", "x"],
        &["setup", "--only", "a"],
        &["setup", "now"],
        &["setup", "--max-used-mib", "0"],
        &["first", "1", "--dry-run"],
        &["pause", "--now"],
        &["--version", "now"],
        &["cancel", "x"],
        &["nonsense"],
    ] {
        let refused = queue.gpu(args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        // The help is long, and what was wrong must not scroll away above it.
        let said = String::from_utf8_lossy(&refused.stderr).to_string();
        assert!(
            said.lines().last().is_some_and(|line| line.starts_with("gpu: ")),
            "{said}"
        );
    }
    let missing = queue.job("a", FREE, &["no-such-program"]).finished();
    assert_eq!(missing.status.code(), Some(125));
    assert!(text(&missing).contains("cannot start no-such-program"));
    assert_eq!(queue.gpu(&["wait", "99"]).status.code(), Some(125));
}

#[test]
fn a_command_that_starts_the_runner_returns_while_the_job_goes_on() {
    let queue = Queue::new();
    let mut client = queue.start("a", "running", "time.sleep(60)");
    client.kill().unwrap();
    client.wait().unwrap();
    queue.kill_runner();
    queue.ok(&["status"]);
    queue.wait_for_status("running  a  ");
}

#[test]
fn cancelling_after_the_runner_died_does_not_start_the_job_again() {
    let queue = Queue::new();
    let mut client = queue.start("a", "running", "hold(); add('starts', 'x'); time.sleep(20)");
    queue.wait_for_file("starts");
    client.kill().unwrap();
    client.wait().unwrap();
    queue.kill_runner();
    queue.ok(&["cancel", "1"]);
    assert_eq!(queue.gpu(&["wait", "1"]).status.code(), Some(130));
    assert_eq!(queue.read("starts"), "x");
    assert!(!queue.is_locked("busy"));
}

#[test]
fn time_spent_frozen_does_not_count_as_run_time() {
    let queue = Queue::new();
    let running = queue.start("a", "running", "time.sleep(60)");
    let waiting = queue.start("b", "waiting", "pass");
    queue.ok(&["pause"]);
    assert!(
        queue
            .ok(&["status"])
            .contains("waiting  b  ~5 min, starts after gpu resume")
    );
    queue.edit_state(|state| {
        let phase = &mut state["jobs"][0]["phase"]["Running"];
        let started = phase["since"].as_u64().unwrap();
        phase["since"] = (started - 600).into();
        phase["frozen_at"] = (started - 530).into();
    });
    assert!(queue.ok(&["status"]).contains("frozen  a  1 of ~5 min"));
    queue.ok(&["resume"]);
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("running  a  1 of ~5 min") && status.contains("waiting  b  ~5 min, starts in ~4 min"),
        "{status}"
    );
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
    let mut client = queue.run("a", "pass").current_dir(&folder).spawn().unwrap();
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
fn a_job_whose_log_was_deleted_still_starts_stops_and_cancels() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let mut client = queue.start("a", "waiting", "count_up()");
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
    let old = queue.start("old", "running", "hold(); add('started', 'x'); time.sleep(60)");
    queue.wait_for_file("started");
    assert!(queue.is_locked("busy"));
    fs::remove_file(queue.path("state.json")).unwrap();
    let new = queue
        .run("new", "hold(); time.sleep(2); print('new ran'); sys.exit(7)")
        .finished();
    assert_eq!((text(&new).as_str(), new.status.code()), ("new ran", Some(7)));
    finish(old);
}

#[test]
fn a_job_that_ends_after_a_hundred_later_ones_keeps_its_exit_code() {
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
    queue.ok(&["resume"]);
    assert_eq!(finish(client).status.code(), Some(7));
    assert_eq!(queue.gpu(&["wait", "2"]).status.code(), Some(7));
}

#[test]
fn piped_input_is_refused_and_a_job_reads_end_of_input() {
    let queue = Queue::new();
    let mut client = queue
        .job("a", FREE, &[PYTHON, "-"])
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
        .job("a", FREE, &[PYTHON, "-"])
        .stdin(fs::File::open(queue.path("input")).unwrap())
        .finished();
    assert_eq!(from_file.status.code(), Some(2));
    let script = "print(sys.stdin.isatty(), repr(sys.stdin.read()))";
    let mut empty = queue.run("a", script).stdin(Stdio::piped()).spawn().unwrap();
    drop(empty.stdin.take());
    assert_eq!(text(&finish(empty)), "False ''");
}

#[test]
fn a_reader_that_leaves_early_changes_nothing() {
    let queue = Queue::new();
    let script = "print('x', flush=True); time.sleep(1); print('y'); sys.exit(7)";
    let mut client = queue.run("a", script).spawn().unwrap();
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
        queue.start("a", "waiting", "print('start', START)"),
        queue.start("b", "waiting", "pass"),
    ];
    queue.edit_state(|state| {
        state["jobs"][0]["phase"] =
            serde_json::json!({"Running": {"since": 1, "frozen_at": null, "cancel": false, "gpus": ["GPU-a"]}});
    });
    queue.ok(&["resume"]);
    let [a, b] = jobs.map(finish);
    assert_eq!(
        (text(&a).as_str(), a.status.code(), b.status.code()),
        ("start 1", Some(0), Some(0))
    );
}

#[test]
fn a_cancel_during_a_stopping_pause_is_kept() {
    let queue = Queue::new();
    let (client, pause) = queue.kill_by_pause();
    queue.ok(&["cancel", "1"]);
    assert!(finish(pause).status.success());
    queue.ok(&["resume"]);
    assert_eq!(finish(client).status.code(), Some(130));
    assert_eq!(queue.read("starts"), "x");
}

#[test]
fn a_job_whose_saved_environment_is_gone_is_given_up() {
    let queue = Queue::new();
    queue.ok(&["pause"]);
    let client = queue.start("a", "waiting", "pass");
    fs::remove_file(queue.path("1.env")).unwrap();
    queue.ok(&["resume"]);
    let output = finish(client);
    assert_eq!(output.status.code(), Some(125));
    assert!(text(&output).contains("saved environment"), "{}", text(&output));
}

#[test]
fn a_pause_replaced_by_another_command_returns() {
    let queue = Queue::new();
    let client = queue.start("a", "running", "time.sleep(60)");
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
fn a_job_keeps_the_output_of_both_streams_and_of_its_earlier_starts() {
    let queue = Queue::new();
    let script = "for i in range(1, 201):
    print(f'out{START}-{i}', flush=True)
    print(f'err{START}-{i}', file=sys.stderr, flush=True)
add('starts', 'x')
if START == '1': time.sleep(60)";
    let client = queue.run("a", script).spawn().unwrap();
    queue.stop_and_resume_after("starts");
    assert_output_of_two_starts(&finish(client));
}

#[test]
fn a_job_that_ends_while_nothing_can_be_saved_is_not_run_again() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let short = "add('short', START); wait_for('go')";
    let long = "add('long', START); wait_for('end')";
    let jobs = [queue.start("a", "running", short), queue.start("b", "running", long)];
    queue.wait_for_file("short");
    queue.wait_for_file("long");
    // Folders in place of the files it writes fail as a full disk does.
    let blocked = ["state.new", "runner.log"].map(|name| queue.path(name));
    for path in &blocked {
        fs::create_dir(path).unwrap();
    }
    fs::write(queue.path("go"), "").unwrap();
    sleep(Duration::from_secs(3));
    for path in &blocked {
        fs::remove_dir(path).unwrap();
    }
    fs::write(queue.path("end"), "").unwrap();
    for job in jobs {
        assert_eq!(finish(job).status.code(), Some(0));
    }
    assert_eq!((queue.read("short").as_str(), queue.read("long").as_str()), ("1", "1"));
}

#[test]
fn a_running_job_can_be_cancelled_while_nvidia_smi_hangs() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let running = queue.start("a", "running", "time.sleep(60)");
    fs::write(queue.path("hang"), "").unwrap();
    let waiting = queue.run("b", "pass").spawn().unwrap();
    wait_until("the second job to be queued", || queue.path("2.log").exists());
    sleep(Duration::from_secs(3));
    let start = Instant::now();
    queue.ok(&["cancel", "1"]);
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    fs::remove_file(queue.path("hang")).unwrap();
    assert_eq!(finish(running).status.code(), Some(130));
    assert_eq!(finish(waiting).status.code(), Some(0));
}

#[test]
fn a_waiting_job_that_needs_more_gpus_than_are_left_says_so() {
    let queue = Queue::with_cards(&TWO_CARDS);
    queue.ok(&["pause"]);
    let mut command = queue.command(&["run", "--name", "both", "--mins", "7", "--gpus", "2", "--"]);
    let mut client = command.args(python("pass")).spawn().unwrap();
    wait_for_message(&mut client, "gpu: waiting");
    assert!(queue.setup(&["--only", "1"]).finished().status.success());
    queue.ok(&["resume"]);
    let reason = "cannot start: it needs 2 GPUs, and gpu setup registered 1";
    wait_for_message(&mut client, reason);
    assert!(queue.ok(&["status"]).contains(reason));
    let refused = queue.gpu(&["first", "1"]);
    assert_eq!(refused.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("job 1 cannot start: it needs 2 GPUs"));
    assert!(queue.run("behind", "pass").finished().status.success());
    queue.ok(&["cancel", "1"]);
    finish(client);
}

#[test]
fn the_setup_does_not_take_the_memory_of_the_queues_own_job_for_normal() {
    let queue = Queue::new();
    let client = queue.start("a", "running", "time.sleep(60)");
    queue.set_cards(&["0, GPU-a, 3000, 8000, 90, Test GPU"]);
    let refused = queue.setup(&[]).finished();
    assert_eq!(refused.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("a job of this queue is running"));
    assert!(queue.setup(&["--max-used-mib", "2500"]).finished().status.success());
    queue.ok(&["cancel", "1"]);
    finish(client);
}

#[test]
fn a_loop_over_a_file_is_told_how_to_give_its_jobs_no_input() {
    let queue = Queue::new();
    let list = queue.path("list");
    fs::write(&list, "one\ntwo\n").unwrap();
    let mut file = fs::File::open(&list).unwrap();
    let refused = queue.run("a", "pass").stdin(file.try_clone().unwrap()).finished();
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("< /dev/null"));
    std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0)).unwrap();
    assert!(queue.run("a", "pass").stdin(file).finished().status.success());
}

#[test]
fn a_job_behind_one_that_takes_longer_than_estimated_waits_for_that_job() {
    let queue = Queue::new();
    let running = queue.start("a", "running", "time.sleep(60)");
    let waiting = queue.start("b", "waiting", "pass");
    queue.edit_state(|state| {
        let since = &mut state["jobs"][0]["phase"]["Running"]["since"];
        *since = (since.as_u64().unwrap() - 600).into();
    });
    let status = queue.ok(&["status"]);
    assert!(
        status.contains("waiting  b  ~5 min, starts when a job ahead of it ends"),
        "{status}"
    );
    queue.ok(&["cancel", "1"]);
    finish(running);
    finish(waiting);
}

#[test]
fn the_next_job_says_what_it_waits_for_when_another_program_fills_the_last_gpu() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let running = queue.start("a", "running", "time.sleep(60)");
    queue.set_cards(&[TWO_CARDS[0], "1, GPU-b, 20000, 24000, 90, Other Test GPU"]);
    let mut waiting = queue.run("b", "pass").spawn().unwrap();
    wait_for_message(
        &mut waiting,
        "next, starts when 1 of the 2 GPUs runs no job and has enough free memory",
    );
    queue.ok(&["cancel", "1"]);
    finish(running);
    assert!(finish(waiting).status.success());
}

#[test]
fn a_queue_of_another_version_is_called_that() {
    let queue = Queue::new();
    fs::write(queue.path("state.json"), r#"{"last_id": 1, "jobs": [{"id": 1}]}"#).unwrap();
    let refused = queue.gpu(&["status"]);
    let error = String::from_utf8_lossy(&refused.stderr).to_string();
    fs::remove_file(queue.path("state.json")).unwrap();
    assert_eq!(refused.status.code(), Some(125));
    assert!(
        error.contains("another version") && error.contains("state.json"),
        "{error}"
    );
}

#[test]
fn a_runner_that_cannot_read_the_queue_leaves_it_to_the_version_that_can() {
    let queue = Queue::new();
    fs::write(queue.path("state.json"), r#"{"last_id": 1, "jobs": [{"id": 1}]}"#).unwrap();
    queue.ok(&["start-runner"]);
    queue.wait_for_file("runner.log");
    sleep(Duration::from_secs(1));
    let is_held = queue.is_locked("runner.lock");
    fs::remove_file(queue.path("state.json")).unwrap();
    assert!(!is_held);
}

#[test]
fn a_job_does_not_start_on_the_free_memory_of_before_a_pause() {
    let queue = Queue::new();
    fs::write(queue.path("slow"), "").unwrap();
    let mut client = queue.run("a", "pass").spawn().unwrap();
    queue.wait_for_file("asked");
    queue.ok(&["pause"]);
    fs::remove_file(queue.path("slow")).unwrap();
    queue.set_cards(&["0, GPU-a, 7000, 8000, 90, Test GPU"]);
    sleep(Duration::from_secs(2));
    queue.ok(&["resume"]);
    sleep(Duration::from_secs(3));
    assert!(client.try_wait().unwrap().is_none());
    queue.set_cards(&[CARD]);
    assert!(finish(client).status.success());
}

#[test]
fn a_job_gets_a_gpu_that_is_still_registered_when_it_starts() {
    let queue = Queue::with_cards(&TWO_CARDS);
    fs::write(queue.path("slow"), "").unwrap();
    let client = queue.run("a", SHOW_GPUS).spawn().unwrap();
    queue.wait_for_file("asked");
    fs::remove_file(queue.path("slow")).unwrap();
    assert!(queue.setup(&["--only", "1"]).finished().status.success());
    assert_eq!(text(&finish(client)), "1 PCI_BUS_ID");
}

#[test]
fn a_fault_that_lasts_is_noted_once() {
    let queue = Queue::new();
    let client = queue.start("a", "running", "wait_for('go')");
    fs::create_dir(queue.path("state.new")).unwrap();
    fs::write(queue.path("go"), "").unwrap();
    sleep(Duration::from_secs(5));
    fs::remove_dir(queue.path("state.new")).unwrap();
    assert!(finish(client).status.success());
    assert_eq!(queue.read("runner.log").lines().count(), 1);
}

#[test]
fn help_and_the_version_are_shown_wherever_they_are_asked_for() {
    let queue = Queue::new();
    for args in [
        &["help"][..],
        &["--help"],
        &["-h"],
        &["run", "--help"],
        &["run", "--name", "a", "-h"],
        &["setup", "--help"],
        &["pause", "--help"],
    ] {
        let output = queue.gpu(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(text(&output).contains("gpu run --name NAME"), "{args:?}");
    }
    assert!(
        queue.ok(&["status"]).contains("queue: empty"),
        "the help paused the queue"
    );
    assert_eq!(queue.ok(&["--version"]), concat!("gpu ", env!("CARGO_PKG_VERSION")));
    // After the --, they are the command's.
    let show = "import sys; print(*sys.argv[1:])";
    let output = queue
        .job("a", FREE, &[PYTHON, "-c", show, "--help", "-h", "--version"])
        .finished();
    assert_eq!(text(&output), "--help -h --version");
}

#[test]
fn a_job_on_a_gpu_that_the_setup_dropped_does_not_delay_the_others_in_the_estimate() {
    let queue = Queue::with_cards(&TWO_CARDS);
    let running = ["a", "b"].map(|name| queue.start(name, "running", "time.sleep(60)"));
    assert!(queue.ok(&["status"]).contains("running  a  on GPU 0"));
    let only_1 = queue.setup(&["--only", "1", "--max-used-mib", "4000"]).finished();
    assert!(only_1.status.success());
    let waiting = queue.start("c", "waiting", "pass");
    let status = queue.ok(&["status"]);
    assert!(status.contains("waiting  c  ~5 min, starts in ~5 min"), "{status}");
    for id in ["1", "2"] {
        queue.ok(&["cancel", id]);
    }
    for job in running {
        finish(job);
    }
    assert!(finish(waiting).status.success());
}

#[test]
fn a_name_that_would_reverse_a_line_is_not_printed_as_it_is() {
    let queue = Queue::new();
    assert!(
        queue
            .job("a\u{202e}b", FREE, &[PYTHON, "-c", ""])
            .finished()
            .status
            .success()
    );
    let status = queue.ok(&["status"]);
    assert!(status.contains("finished  a?b  "), "{status:?}");
}

#[test]
fn a_queue_whose_job_has_no_proper_mark_is_not_used() {
    let queue = Queue::new();
    assert!(queue.run("a", "pass").finished().status.success());
    wait_until("the runner to end", || !queue.is_locked("runner.lock"));
    let state = queue.read("state.json");
    for mark in ["", "PATH", "1-2-x.", "1-2-3"] {
        queue.edit_state(|state| state["jobs"][0]["marker"] = mark.into());
        let refused = queue.gpu(&["status"]);
        let error = String::from_utf8_lossy(&refused.stderr).to_string();
        assert_eq!(refused.status.code(), Some(125), "{mark:?}");
        assert!(error.contains("state.json"), "{error}");
    }
    fs::write(queue.path("state.json"), state).unwrap();
    assert!(queue.ok(&["status"]).contains("finished  a  "));
}
