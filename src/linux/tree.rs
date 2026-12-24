//! A job's main process and everything it started, all below one keeper process.

use super::processes::{descendants, first_argument_is, is_stopped_or_gone, marked, signal};
use super::{KEEP, LONGEST_WAIT_FOR_DEATH, exit_code};
use std::collections::HashSet;
use std::io::Result;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub struct Tree {
    keeper: Child,
    marker: String,
}

impl Tree {
    /// `marker` must be in the command's environment.
    pub fn start(mut command: Command, marker: &str) -> Result<Tree> {
        Ok(Tree {
            keeper: command.stdin(Stdio::piped()).spawn()?,
            marker: marker.to_string(),
        })
    }

    /// Known once nothing of the job is left.
    pub fn exit_code(&mut self) -> Result<Option<i32>> {
        Ok(self.keeper.try_wait()?.map(exit_code))
    }

    pub fn kill(&mut self) -> Result<()> {
        if self.keeper.try_wait()?.is_none() {
            // The job may have stopped its parent.
            signal(&[self.keeper.id() as i32], libc::SIGCONT);
        }
        // This closes the keeper's input first, and that makes it end the job.
        let status = self.keeper.wait()?;
        if status.signal().is_some() {
            kill_leftovers(&self.marker);
        }
        Ok(())
    }

    pub fn freeze(&mut self) -> Result<()> {
        // A process can start another before its own turn to freeze, and a look misses one whose parent dies
        // meanwhile, so look until two in a row find none that is new.
        let mut frozen = HashSet::new();
        let mut looks_in_vain = 0;
        while looks_in_vain < 2 {
            let mut new = descendants(self.keeper.id());
            new.retain(|id| frozen.insert(*id));
            looks_in_vain = if new.is_empty() { looks_in_vain + 1 } else { 0 };
            new.into_iter().for_each(stop);
        }
        Ok(())
    }

    pub fn thaw(&mut self) {
        let mut children_first = descendants(self.keeper.id());
        children_first.reverse();
        signal(&children_first, libc::SIGCONT);
    }
}

/// Returns once the process has stopped, so that it does not see its children stop after it. A shell with job
/// control would take them for ended and go on.
fn stop(id: i32) {
    signal(&[id], libc::SIGSTOP);
    // One that is in a driver call stops later.
    for _ in 0..20 {
        if is_stopped_or_gone(id) {
            return;
        }
        sleep(Duration::from_millis(1));
    }
}

/// The keeper ends the job when its runner dies. If the keeper was killed too, the marker finds the rest.
pub fn kill_leftovers(marker: &str) {
    let start = Instant::now();
    loop {
        let mut left = marked(marker);
        if left.is_empty() || start.elapsed() > LONGEST_WAIT_FOR_DEATH {
            return;
        }
        left.retain(|id| !first_argument_is(*id, KEEP));
        signal(&left, libc::SIGKILL);
        sleep(Duration::from_millis(5));
    }
}
