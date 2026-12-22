//! Each queued job is one ticket file that its process holds open. Windows deletes the
//! file when that process ends, so a crashed job cannot block the queue.

use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Result, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE};

const DELETE: u32 = 0x0001_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_DELETE: u32 = 4;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

pub struct Queue {
    dir: PathBuf,
}

pub struct Ticket {
    pub number: u64,
    file: File,
}

pub enum State {
    Waiting,
    Running { since: u64 },
}

pub struct Entry {
    pub number: u64,
    pub name: String,
    pub mins: u64,
    pub pid: u32,
    pub dir: String,
    pub state: State,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Queue {
    pub fn open() -> Result<Queue> {
        let dir = match std::env::var_os("GPU_QUEUE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => {
                let base = std::env::var_os("LOCALAPPDATA")
                    .ok_or(Error::other("LOCALAPPDATA is not set"))?;
                Path::new(&base).join("gpu-queue")
            }
        };
        fs::create_dir_all(&dir)?;
        Ok(Queue { dir })
    }

    pub fn join(&self, name: &str, mins: u64) -> Result<Ticket> {
        let _guard = self.lock()?;
        let number = self.live_entries()?.last().map_or(1, |e| e.number + 1);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(self.ticket_path(number))?;
        let dir = std::env::current_dir()?;
        file.write_all(
            format!(
                "{name}\n{mins}\n{}\n{}\n",
                std::process::id(),
                dir.display()
            )
            .as_bytes(),
        )?;
        Ok(Ticket { number, file })
    }

    pub fn mark_running(&self, ticket: &mut Ticket) -> Result<()> {
        let _guard = self.lock()?;
        ticket.file.write_all(format!("{}\n", now()).as_bytes())
    }

    /// Live tickets, first in line first.
    pub fn entries(&self) -> Result<Vec<Entry>> {
        let _guard = self.lock()?;
        self.live_entries()
    }

    fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn ticket_path(&self, number: u64) -> PathBuf {
        self.dir.join(format!("{number}.ticket"))
    }

    fn live_entries(&self) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let path = item?.path();
            if path.extension().is_none_or(|e| e != "ticket") {
                continue;
            }
            let number = path.file_stem().and_then(|s| s.to_str()?.parse().ok());
            let Some(number) = number else { continue };
            if !is_held(&path)? {
                continue;
            }
            match fs::read_to_string(&path) {
                Ok(text) => entries.push(
                    parse(number, &text)
                        .ok_or(Error::other(format!("{} is malformed", path.display())))?,
                ),
                Err(e) if is_gone(&e) => {}
                Err(e) => return Err(e),
            }
        }
        entries.sort_by_key(|e| e.number);
        Ok(entries)
    }
}

/// A holder denies write access to others, so opening for write succeeds only on a ticket
/// left behind by a power cut. That one is removed.
fn is_held(path: &Path) -> Result<bool> {
    match OpenOptions::new()
        .access_mode(GENERIC_READ | GENERIC_WRITE)
        .open(path)
    {
        Ok(_) => fs::remove_file(path).map(|()| false),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(true),
        Err(e) if is_gone(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Windows reports a file whose deletion is in progress as access denied.
fn is_gone(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::PermissionDenied
    )
}

fn parse(number: u64, text: &str) -> Option<Entry> {
    let mut lines = text.lines();
    Some(Entry {
        number,
        name: lines.next()?.to_string(),
        mins: lines.next()?.parse().ok()?,
        pid: lines.next()?.parse().ok()?,
        dir: lines.next()?.to_string(),
        state: match lines.next() {
            Some(since) => State::Running {
                since: since.parse().ok()?,
            },
            None => State::Waiting,
        },
    })
}
