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
mod devices;
mod process;
mod runner;
mod store;

#[cfg(windows)]
#[path = "windows/mod.rs"]
mod system;
#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod system;
#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("gpu runs on Windows and Linux, the systems NVIDIA has drivers for");

use devices::Choices;
use std::process::exit;
use store::{Pause, Request, Store};

const USAGE: &str = "\
One queue for this computer's NVIDIA GPUs. A job has its GPU to itself, first come first served.

  gpu setup [--only 0,2] [--max-used-mib M] [--nvidia-smi PATH]
                         register the GPUs; once per computer, while no work is on them
  gpu run --name NAME --mins N [--gpus N] [--max-used-mib M] -- COMMAND [ARGS...]
  gpu status
  gpu wait ID            follow a job again, for example after a restart
  gpu cancel ID          end a job at once, or take it out of the queue
  gpu first ID           put a waiting job at the front; does not stop a running job
  gpu pause [--stop]     freeze the running jobs and start nothing new
  gpu resume

run queues COMMAND, follows its output and exits with its exit code. Both of COMMAND's output
streams come out on standard output. The job starts when its turn comes and a GPU is free: no
job of the queue has it, and other programs use less of its memory than the limit from gpu
setup, or than M MiB. --gpus asks for more than one. --mins is your estimate in whole minutes;
it is shown to others and not enforced. On a computer with several GPUs, CUDA_VISIBLE_DEVICES
tells COMMAND which it got.

The job belongs to a background runner, so it continues if the gpu run command is stopped;
gpu cancel stops it. COMMAND gets no input; give it a file instead. Whatever COMMAND started is
killed when COMMAND exits. For WSL on Windows: gpu run ... -- wsl -e COMMAND

After a restart or a crash, an unfinished job is started again from its first line once you
sign in, so COMMAND should resume from its own checkpoint. GPU_QUEUE_START is 1 on the first
start and higher on later ones. After 5 interruptions the job is given up.

On Linux, restarts need systemd; without it, run gpu status after one. A job that a sign-out
or a shutdown stops gets SIGTERM and up to 60 seconds to save, which is not counted as an
interruption. loginctl enable-linger starts jobs with the computer, whoever is signed in.

pause keeps a job's progress and its GPU memory. pause --stop frees the memory: the job is
ended, and resume starts it again as after a restart. cancel and pause --stop end a job at
once: it gets no signal that it could catch to save its work.

Agents: first, pause and resume affect other sessions' jobs, so ask the user before using them.

Exit codes of gpu itself: 2 bad usage, 125 it could not do what was asked or the job was given
up, 130 cancelled.";

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    #[cfg(target_os = "linux")]
    system::expect_children();
    let args: std::result::Result<Vec<String>, _> = std::env::args_os().skip(1).map(|arg| arg.into_string()).collect();
    let args = args.unwrap_or_else(|arg| usage_error(&format!("{} is not valid Unicode", arg.display())));
    exit(dispatch(&args).unwrap_or_else(|error| {
        tell!("gpu: {error}");
        125
    }));
}

fn dispatch(args: &[String]) -> Result<i32> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    #[cfg(target_os = "linux")]
    if let [system::KEEP, _, ..] = words[..] {
        return system::keep(&args[1..]);
    }
    // What follows the -- belongs to the job's command.
    let mut own = words.iter().take_while(|word| **word != "--");
    if words.first() == Some(&"help") || own.any(|word| ["--help", "-h"].contains(word)) {
        say!("{USAGE}");
        return Ok(0);
    }
    if matches!(words[..], ["--version" | "-V"]) {
        say!("gpu-broken {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let store = Store::open()?;
    match words[..] {
        ["setup", ..] => match parse_setup(&args[1..]) {
            Ok(choices) => client::setup(&store, choices),
            Err(message) => usage_error(&message),
        },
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
    tell!("{USAGE}\n\ngpu: {message}");
    exit(2)
}

fn job_id(text: &str) -> u64 {
    text.parse()
        .unwrap_or_else(|_| usage_error(&format!("{text} is not a job id")))
}

fn parse_setup(args: &[String]) -> std::result::Result<Choices, String> {
    let mut choices = Choices::default();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--only" => {
                let indexes = value()?.split(',').map(|index| whole_number(flag, index.trim()));
                choices.only = indexes.collect::<std::result::Result<_, _>>()?;
            }
            "--max-used-mib" => choices.max_used_mib = Some(at_least_1(flag, value()?)?.into()),
            "--nvidia-smi" => choices.nvidia_smi = Some(value()?.into()),
            _ => return Err(format!("unexpected {flag}")),
        }
    }
    Ok(choices)
}

fn parse_run(args: &[String]) -> std::result::Result<Request, String> {
    let (mut name, mut mins, mut gpus, mut max_used_mib) = (None, None, 1, None);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if flag == "--" {
            break;
        }
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--name" => name = Some(value()?.clone()),
            "--mins" => mins = Some(whole_number(flag, value()?)?),
            "--gpus" => gpus = at_least_1(flag, value()?)?,
            "--max-used-mib" => max_used_mib = Some(at_least_1(flag, value()?)?.into()),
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
        mins: mins.ok_or("--mins is required")?.into(),
        gpus: gpus as usize,
        max_used_mib,
        command,
    })
}

fn at_least_1(flag: &str, value: &str) -> std::result::Result<u32, String> {
    match whole_number(flag, value)? {
        0 => Err(format!("{flag} must be at least 1")),
        number => Ok(number),
    }
}

fn whole_number(flag: &str, value: &str) -> std::result::Result<u32, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} needs a whole number, got {value}"))
}
