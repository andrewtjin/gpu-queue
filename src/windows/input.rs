//! A job may start hours later or a second time, so input piped to gpu run cannot reach it.

use std::fs::File;
use std::io::{Result, Seek, stdin};
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::ptr::null_mut;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

pub fn is_waiting() -> Result<bool> {
    let input = stdin();
    let handle = input.as_raw_handle();
    match unsafe { GetFileType(handle) } {
        FILE_TYPE_DISK => {
            let mut file = File::from(input.as_handle().try_clone_to_owned()?);
            Ok(file.metadata()?.len() > file.stream_position()?)
        }
        FILE_TYPE_PIPE => {
            let start = Instant::now();
            loop {
                let mut available = 0;
                let open = unsafe { PeekNamedPipe(handle, null_mut(), 0, null_mut(), &mut available, null_mut()) } != 0;
                // PowerShell sends the input a moment after it starts the program.
                if available > 0 || !open || start.elapsed() > Duration::from_millis(250) {
                    return Ok(available > 0);
                }
                sleep(Duration::from_millis(10));
            }
        }
        _ => Ok(false),
    }
}
