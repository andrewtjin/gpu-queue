//! The parent of everything a job starts. Linux hands it every process whose own parent is gone, so none
//! can leave the job. It ends them all when the job's main process exits, and when the runner closes the
//! keeper's input or dies.

use super::processes::{descendants, signal};
use super::{LONGEST_WAIT_FOR_DEATH, catch_end_signal, exit_code, limits, told_to_end};
use crate::Result;
use crate::runner::GIVEN_UP;
use std::io::pipe;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, id};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub const KEEP: &str = "keep-job";
const LOOK_EVERY_MS: i32 = 50;

pub fn keep(command: &[String]) -> Result<i32> {
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1);
        // It must outlive the job, which may signal its parent, and a sign-out, which signals both. The job
        // would inherit an ignored signal, but not a handler.
        let harmless = [
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGALRM,
        ];
        for number in harmless {
            libc::signal(number, do_nothing as *const () as libc::sighandler_t);
        }
    }
    catch_end_signal();
    let main = match start(command) {
        Ok(id) => id,
        Err(error) => {
            tell!("gpu: cannot start {}: {error}", command[0]);
            return Ok(GIVEN_UP);
        }
    };
    let mut code = None;
    let mut ending = None;
    loop {
        let mut status = 0;
        match unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } {
            // No process is left.
            -1 => break,
            // At a sign-out a script dies at once, while a program it started may still be saving.
            0 if (code.is_some() && told_to_end().is_none()) || runner_let_go() => {
                // One that is stuck in a driver call dies later.
                if ending.get_or_insert_with(Instant::now).elapsed() > LONGEST_WAIT_FOR_DEATH {
                    break;
                }
                signal(&descendants(id()), libc::SIGKILL);
                sleep(Duration::from_millis(5));
            }
            ended if ended == main => code = Some(exit_code(ExitStatus::from_raw(status))),
            _ => {}
        }
    }
    Ok(code.unwrap_or(GIVEN_UP))
}

extern "C" fn do_nothing(_: i32) {}

fn start(command: &[String]) -> std::io::Result<i32> {
    // Programs take /dev/null for something to read from; a pipe with no writer reads as end of input.
    let (input, _) = pipe()?;
    let mut job = Command::new(&command[0]);
    job.args(&command[1..]).stdin(input).process_group(0);
    limits::give(&mut job);
    unsafe {
        job.pre_exec(|| {
            // Only for the case that the keeper itself is killed.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        })
    };
    Ok(job.spawn()?.id() as i32)
}

/// Waits a moment for it, which sets the pace of the loop.
fn runner_let_go() -> bool {
    let mut input = libc::pollfd {
        fd: 0,
        events: 0,
        revents: 0,
    };
    unsafe { libc::poll(&mut input, 1, LOOK_EVERY_MS) > 0 }
}
