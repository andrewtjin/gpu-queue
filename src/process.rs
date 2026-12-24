//! A started job: its processes, and a thread that writes what they print to the job's log.

use crate::system::Tree;
use std::fs::File;
use std::io::{PipeReader, Read, Result, Write, pipe};
use std::process::Command;
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};

const LONGEST_WAIT_FOR_OUTPUT: Duration = Duration::from_secs(5);

pub struct Process {
    tree: Tree,
    output: JoinHandle<()>,
}

impl Process {
    /// `marker` must be in the command's environment.
    pub fn start(mut command: Command, marker: &str, log: File) -> Result<Process> {
        // Given the log itself, WSL overwrites the lines of one stream with those of the other.
        let (output, stdout) = pipe()?;
        command.stderr(stdout.try_clone()?).stdout(stdout);
        // The tree drops the command, so only the job's processes hold the pipe's writing end.
        let tree = Tree::start(command, marker)?;
        Ok(Process {
            tree,
            output: thread::spawn(|| keep(output, log)),
        })
    }

    pub fn exit_code(&mut self) -> Result<Option<i32>> {
        self.tree.exit_code()
    }

    pub fn freeze(&mut self) -> Result<()> {
        self.tree.freeze()
    }

    pub fn thaw(&mut self) {
        self.tree.thaw();
    }

    /// Returns once everything is dead and its output is in the log.
    pub fn kill(&mut self) -> Result<()> {
        self.tree.kill()?;
        let start = Instant::now();
        while !self.output.is_finished() && start.elapsed() < LONGEST_WAIT_FOR_OUTPUT {
            sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

fn keep(mut output: PipeReader, mut log: File) {
    let mut chunk = [0; 65536];
    while let Ok(length @ 1..) = output.read(&mut chunk) {
        // The job must not stall because its log cannot be written.
        let _ = log.write_all(&chunk[..length]);
    }
}
