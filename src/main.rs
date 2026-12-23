/// Prints a line, and goes on if nobody reads it any more.
macro_rules! say {
    ($($text:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($text)*);
    }};
}

macro_rules! tell {
    ($($text:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($text)*);
    }};
}

mod client;
mod input;
mod runner;
mod secret;
mod store;
mod tree;
mod vram;
mod wsl;

use std::process::exit;
use store::{Pause, Request, Store};

const USAGE: &str = "\
One queue for this machine's NVIDIA GPU. Jobs run one at a time, first come first served.

  gpu run --name NAME --mins N [--max-used-mib M] -- COMMAND [ARGS...]
  gpu status
  gpu wait ID            follow a job again, for example after a restart
  gpu cancel ID
  gpu first ID           put a waiting job at the front; does not stop the running job
  gpu pause [--stop]     freeze the running job and start nothing new
  gpu resume

run queues COMMAND, follows its output and exits with its exit code. The job starts when its
turn comes and GPU memory in use is below M MiB (default 2500). N is your estimate in whole
minutes; it is shown to others and not enforced. The job belongs to a background runner, so
it continues if the gpu run command is stopped; gpu cancel stops it. COMMAND gets no input;
give it a file instead. Whatever COMMAND started is killed when COMMAND exits, except a
detached Linux process with a cleared environment. For WSL: gpu run ... -- wsl -e COMMAND

After a reboot or a crash, an unfinished job is started again from its first line once you
sign in, so COMMAND should resume from its own checkpoint. GPU_QUEUE_START is 1 on the first
start and higher on later ones. After 5 interruptions the job is given up.

pause keeps the job's progress and its GPU memory. pause --stop frees the memory: the job is
stopped, and resume starts it again as after a reboot.

Agents: first, pause and resume affect other sessions' jobs, so ask the user before using them.

Exit codes of gpu itself: 2 bad usage, 125 internal failure or job given up, 130 cancelled.";

const DEFAULT_MAX_USED_MIB: u64 = 2500;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    exit(dispatch(&args).unwrap_or_else(|error| {
        tell!("gpu: {error}");
        125
    }));
}

fn dispatch(args: &[String]) -> Result<i32> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(words[..], ["help" | "--help" | "-h"]) {
        say!("{USAGE}");
        return Ok(0);
    }
    let store = Store::open()?;
    match words[..] {
        ["run", ..] => match parse_run(&args[1..]) {
            Ok(request) => client::run(&store, request),
            Err(message) => usage_error(&message),
        },
        ["status"] => client::status(&store),
        ["wait", id] => client::follow(&store, job_id(id)),
        ["cancel", id] => client::cancel(&store, job_id(id)),
        ["first", id] => client::first(&store, job_id(id)),
        ["pause"] => client::pause(&store, Pause::Freeze),
        ["pause", "--stop"] => client::pause(&store, Pause::Stop),
        ["resume"] => client::resume(&store),
        [runner::START] => runner::start_detached().map(|()| 0),
        [runner::RUN] => runner::run(&store).map(|()| 0),
        _ => usage_error("unknown command or arguments"),
    }
}

fn usage_error(message: &str) -> ! {
    tell!("gpu: {message}\n\n{USAGE}");
    exit(2)
}

fn job_id(text: &str) -> u64 {
    text.parse()
        .unwrap_or_else(|_| usage_error(&format!("{text} is not a job id")))
}

fn parse_run(args: &[String]) -> std::result::Result<Request, String> {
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
    Ok(Request {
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
