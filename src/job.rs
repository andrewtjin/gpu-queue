use std::io::{Error, Result};
use std::mem::size_of;
use std::ptr::null;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Puts this process in a job object whose only handle it holds, so Windows kills
/// everything it started once it is gone, however it ends.
pub fn kill_descendants_on_exit() -> Result<()> {
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        check(AssignProcessToJobObject(job, GetCurrentProcess()))
    }
}

/// The command gets the console's Ctrl+C itself and may save a checkpoint before it exits.
pub fn leave_ctrl_c_to_the_command() -> Result<()> {
    unsafe extern "system" fn handler(event: u32) -> i32 {
        i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }
    check(unsafe { SetConsoleCtrlHandler(Some(handler), 1) })
}
