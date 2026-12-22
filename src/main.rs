mod job;
mod queue;
mod vram;

use queue::{Queue, State, Ticket, now};
use std::process::{Command, exit};
use std::thread::sleep;
use std::time::Duration;

const USAGE: &str = "\
One queue for this machine's NVIDIA GPU. Jobs run one at a time, first come first served.

  gpu run --name NAME --mins N [--max-used-mib M] -- COMMAND [ARGS...]
  gpu status

run waits for its turn and for GPU memory in use to fall below M MiB (default 1500),
runs COMMAND, and exits with its exit code. N is your estimate of the run time in whole
minutes; it is shown to others and not enforced. Everything COMMAND started is killed
when it exits or when gpu itself is killed. For WSL: gpu run ... -- wsl -e COMMAND

Exit codes of gpu itself: 2 for bad usage, 125 for an internal failure.";

const DEFAULT_MAX_USED_MIB: u64 = 1500;
const POLL: Duration = Duration::from_secs(1);
const HELD: &str = "GPU_QUEUE_HELD";
const HIDE_GPU: &str = "CUDA_VISIBLE_DEVICES";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Run {
    name: String,
    mins: u64,
    max_used_mib: u64,
    command: Vec<String>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => match parse_run(&args[1..]) {
            Ok(request) => run(request),
            Err(message) => usage_error(&message),
        },
        Some("status") if args.len() == 1 => status().map(|()| 0),
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => usage_error("expected run or status"),
    };
    exit(result.unwrap_or_else(|error| {
        eprintln!("gpu: {error}");
        125
    }));
}

fn usage_error(message: &str) -> ! {
    eprintln!("gpu: {message}\n\n{USAGE}");
    exit(2)
}

fn parse_run(args: &[String]) -> std::result::Result<Run, String> {
    let (mut name, mut mins, mut max_used_mib) = (None, None, DEFAULT_MAX_USED_MIB);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if flag == "--" {
            break;
        }
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--name" => name = Some(value()?.clone()),
            "--mins" => mins = Some(whole_number(flag, value()?)?),
            "--max-used-mib" => max_used_mib = whole_number(flag, value()?)?,
            _ => return Err(format!("unexpected {flag}; the command goes after --")),
        }
    }
    let name = name.ok_or("--name is required")?;
    if name.trim().is_empty() || name.contains(char::is_control) {
        return Err("--name must be one line of text".into());
    }
    let command: Vec<String> = args.cloned().collect();
    if command.is_empty() {
        return Err("no command after --".into());
    }
    Ok(Run {
        name,
        mins: mins.ok_or("--mins is required")?,
        max_used_mib,
        command,
    })
}

fn whole_number(flag: &str, value: &str) -> std::result::Result<u64, String> {
    value
        .parse::<u32>()
        .map(u64::from)
        .map_err(|_| format!("{flag} needs a whole number, got {value}"))
}

fn run(request: Run) -> Result<i32> {
    // A nested run would wait forever for the ticket its own parent holds.
    if std::env::var_os(HELD).is_some() {
        return launch(&request.command);
    }
    let queue = Queue::open()?;
    let mut ticket = queue.join(&request.name, request.mins)?;
    wait_for_turn(&queue, &ticket)?;
    wait_for_vram(request.max_used_mib);
    queue.mark_running(&mut ticket)?;
    eprintln!("gpu: running {}", request.name);
    job::kill_descendants_on_exit()?;
    launch(&request.command)
}

fn wait_for_turn(queue: &Queue, ticket: &Ticket) -> Result<()> {
    let mut last = String::new();
    loop {
        let entries = queue.entries()?;
        let ahead: Vec<_> = entries
            .iter()
            .filter(|e| e.number < ticket.number)
            .collect();
        let Some(first) = ahead.first() else {
            return Ok(());
        };
        let message = format!("{} ahead, next is {}", ahead.len(), first.name);
        say_once(&mut last, message);
        sleep(POLL);
    }
}

fn wait_for_vram(max_used_mib: u64) {
    let mut last = String::new();
    loop {
        // The laptop's driver resets now and then, so a failed query is waited out.
        match vram::read() {
            Ok(gpu) if gpu.used_mib < max_used_mib => return,
            Ok(_) => say_once(
                &mut last,
                format!(
                    "first in line, waiting for GPU memory in use to fall below {max_used_mib} MiB"
                ),
            ),
            Err(error) => say_once(&mut last, format!("first in line, but {error}; retrying")),
        }
        sleep(POLL);
    }
}

fn say_once(last: &mut String, message: String) {
    if *last != message {
        eprintln!("gpu: {message}");
        *last = message;
    }
}

fn launch(command: &[String]) -> Result<i32> {
    job::leave_ctrl_c_to_the_command()?;
    let mut child = Command::new(&command[0]);
    child.args(&command[1..]).env(HELD, "1");
    if std::env::var(HIDE_GPU).is_ok_and(|v| v == "-1") {
        child.env_remove(HIDE_GPU);
    }
    let status = child
        .status()
        .map_err(|e| format!("cannot start {}: {e}", command[0]))?;
    Ok(status.code().unwrap_or(125))
}

fn status() -> Result<()> {
    match vram::read() {
        Ok(gpu) => println!(
            "GPU: {} of {} MiB used, {}% busy",
            gpu.used_mib, gpu.total_mib, gpu.busy_percent
        ),
        Err(error) => println!("GPU: {error}"),
    }
    let entries = Queue::open()?.entries()?;
    if entries.is_empty() {
        println!("queue: empty");
    }
    let mut wait_mins = 0;
    for entry in entries {
        let left = match entry.state {
            State::Running { since } => {
                let elapsed = now().saturating_sub(since) / 60;
                println!(
                    "running  {}  {elapsed} of ~{} min  pid {}  {}",
                    entry.name, entry.mins, entry.pid, entry.dir
                );
                entry.mins.saturating_sub(elapsed)
            }
            State::Waiting => {
                println!(
                    "waiting  {}  ~{} min, starts in ~{wait_mins} min  pid {}  {}",
                    entry.name, entry.mins, entry.pid, entry.dir
                );
                entry.mins
            }
        };
        wait_mins += left;
    }
    Ok(())
}
