//! A job's main process and everything it started, all below one keeper process.

use super::processes::{descendants, first_argument_is, marked, signal};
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
            signal(&new, libc::SIGSTOP);
        }
        Ok(())
    }

    pub fn thaw(&mut self) {
        signal(&descendants(self.keeper.id()), libc::SIGCONT);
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
