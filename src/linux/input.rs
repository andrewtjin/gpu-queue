//! A job may start hours later or a second time, so input piped to gpu run cannot reach it.

use std::fs::File;
use std::io::{Error, Result, Seek, stdin};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileTypeExt;

pub fn is_waiting() -> Result<bool> {
    let input = stdin();
    let mut file = File::from(input.as_fd().try_clone_to_owned()?);
    let about = file.metadata()?;
    if about.is_file() {
        return Ok(about.len() > file.stream_position()?);
    }
    if !about.file_type().is_fifo() && !about.file_type().is_socket() {
        return Ok(false);
    }
    let mut wait = libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut available: libc::c_int = 0;
    // The other end may write a moment after it starts this program.
    unsafe {
        if libc::poll(&mut wait, 1, 250) < 0 || libc::ioctl(input.as_raw_fd(), libc::FIONREAD, &mut available) < 0 {
            return Err(Error::last_os_error());
        }
    }
    Ok(available > 0)
}
