//! Files that only this user can read.

use std::fs::{self, OpenOptions};
use std::io::{Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        // Never through a link that someone left in its place.
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(data)
}

pub fn load(path: &Path) -> Result<Vec<u8>> {
    fs::read(path)
}
