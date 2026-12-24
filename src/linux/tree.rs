//! A job's main process and everything it started. They are found by the marker in their
//! environment, by the main process's group, and as children of one that was found.

use std::collections::HashSet;
use std::fs;
use std::io::{Error, Result};
use std::mem::zeroed;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

const LONGEST_WAIT_FOR_DEATH: Duration = Duration::from_secs(10);

pub struct Tree {
    main: Child,
    marker: String,
    exit_code: Option<i32>,
    /// The main process's group, until its id can pass to another process.
    group: Option<u32>,
}

impl Tree {
    /// `marker` must be in the command's environment.
    pub fn start(mut command: Command, marker: &str) -> Result<Tree> {
        let main = command.process_group(0).spawn()?;
        Ok(Tree {
            group: Some(main.id()),
            main,
            marker: marker.to_string(),
            exit_code: None,
        })
    }

    pub fn exit_code(&mut self) -> Result<Option<i32>> {
        if self.exit_code.is_some() {
            return Ok(self.exit_code);
        }
        let mut about: libc::siginfo_t = unsafe { zeroed() };
        // Left for `kill` to reap, because until then its id still names its group.
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, self.main.id(), &mut about, options) } != 0 {
            return Err(Error::last_os_error());
        }
        let (id, status) = unsafe { (about.si_pid(), about.si_status()) };
        self.exit_code = match about.si_code {
            _ if id == 0 => None,
            libc::CLD_EXITED => Some(status),
            _ => Some(128 + status),
        };
        Ok(self.exit_code)
    }

    pub fn kill(&mut self) -> Result<()> {
        kill_all(|| members(&self.marker, self.group));
        self.main.wait()?;
        self.group = None;
        Ok(())
    }

    pub fn freeze(&mut self) -> Result<()> {
        // A process can start another before its own turn to freeze, so look again until none is new.
        let mut frozen = HashSet::new();
        loop {
            let mut new = members(&self.marker, self.group);
            new.retain(|id| frozen.insert(*id));
            if new.is_empty() {
                return Ok(());
            }
            signal(&new, libc::SIGSTOP);
        }
    }

    pub fn thaw(&mut self) {
        signal(&members(&self.marker, self.group), libc::SIGCONT);
    }
}

/// Linux does not end a job's processes with the runner.
pub fn kill_leftovers(marker: &str) {
    kill_all(|| members(marker, None));
}

fn kill_all(find: impl Fn() -> Vec<i32>) {
    let start = Instant::now();
    loop {
        let alive = find();
        // One that is stuck in a driver call dies later.
        if alive.is_empty() || start.elapsed() > LONGEST_WAIT_FOR_DEATH {
            return;
        }
        signal(&alive, libc::SIGKILL);
        sleep(Duration::from_millis(5));
    }
}

fn signal(ids: &[i32], signal: i32) {
    for id in ids {
        unsafe { libc::kill(*id, signal) };
    }
}

struct Entry {
    id: i32,
    parent: i32,
    group: i32,
}

/// The living processes of a job, except this program itself.
fn members(marker: &str, group: Option<u32>) -> Vec<i32> {
    let mut others = processes();
    let own = std::process::id() as i32;
    others.retain(|entry| entry.id != own);
    let mut found: HashSet<i32> = others
        .iter()
        .filter(|entry| group.is_some_and(|group| entry.group == group as i32) || has_marker(entry.id, marker))
        .map(|entry| entry.id)
        .collect();
    loop {
        let children: Vec<i32> = others
            .iter()
            .filter(|entry| found.contains(&entry.parent) && !found.contains(&entry.id))
            .map(|entry| entry.id)
            .collect();
        if children.is_empty() {
            return found.into_iter().collect();
        }
        found.extend(children);
    }
}

fn has_marker(id: i32, marker: &str) -> bool {
    fs::read(format!("/proc/{id}/environ"))
        .is_ok_and(|environment| environment.windows(marker.len()).any(|part| part == marker.as_bytes()))
}

fn processes() -> Vec<Entry> {
    let Ok(folder) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    folder
        .filter_map(|entry| {
            let id: i32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
            // The program's name comes before these fields, in brackets, and may hold anything.
            let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
            let state = fields.next()?;
            let entry = Entry {
                id,
                parent: fields.next()?.parse().ok()?,
                group: fields.next()?.parse().ok()?,
            };
            (!matches!(state, "Z" | "X")).then_some(entry)
        })
        .collect()
}
