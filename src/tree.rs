//! A job's main process and everything it started, held in a Windows job object. The runner
//! has the only handle, so Windows kills them all if the runner dies.

use crate::wsl;
use std::io::{Error, ErrorKind, Result};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, OpenProcess, PROCESS_SUSPEND_RESUME};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: HANDLE) -> i32;
    fn NtResumeProcess(process: HANDLE) -> i32;
}

const MOST_PROCESSES: usize = 4096;

pub struct Tree {
    main: Child,
    job: OwnedHandle,
    marker: String,
    /// The open handles keep Windows from reusing these process ids.
    frozen: Vec<(u32, OwnedHandle)>,
}

impl Tree {
    /// `marker` must be in the command's environment.
    pub fn start(command: &mut Command, marker: &str) -> Result<Tree> {
        let job = unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(job)
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        // It starts suspended so that it cannot start anything before it is in the job object.
        let mut main = command.creation_flags(CREATE_SUSPENDED).spawn()?;
        let assigned = check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), main.as_raw_handle()) });
        if let Err(error) = assigned {
            main.kill()?;
            return Err(error);
        }
        unsafe { NtResumeProcess(main.as_raw_handle()) };
        Ok(Tree {
            main,
            job,
            marker: marker.to_string(),
            frozen: Vec::new(),
        })
    }

    pub fn exit_code(&mut self) -> Result<Option<i32>> {
        Ok(self.main.try_wait()?.and_then(|status| status.code()))
    }

    pub fn kill(&mut self) -> Result<()> {
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        self.main.wait()?;
        wsl::signal(&self.marker, "KILL");
        Ok(())
    }

    pub fn freeze(&mut self) -> Result<()> {
        // A process can start another before its own turn to freeze, so look again until none is new.
        loop {
            let running: Vec<u32> = self
                .process_ids()?
                .into_iter()
                .filter(|id| self.frozen.iter().all(|(f, _)| f != id))
                .collect();
            if running.is_empty() {
                break;
            }
            for id in running {
                let process = unsafe { OpenProcess(PROCESS_SUSPEND_RESUME, 0, id) };
                if process.is_null() {
                    let error = Error::last_os_error();
                    if error.kind() == ErrorKind::InvalidInput {
                        continue;
                    }
                    return Err(error);
                }
                let process = unsafe { OwnedHandle::from_raw_handle(process) };
                unsafe { NtSuspendProcess(process.as_raw_handle()) };
                self.frozen.push((id, process));
            }
        }
        wsl::signal(&self.marker, "STOP");
        Ok(())
    }

    pub fn thaw(&mut self) {
        wsl::signal(&self.marker, "CONT");
        for (_, process) in self.frozen.drain(..) {
            unsafe { NtResumeProcess(process.as_raw_handle()) };
        }
    }

    fn process_ids(&self) -> Result<Vec<u32>> {
        // The list is two 32-bit counts and then one pointer-sized id per process.
        let mut list = vec![0usize; 1 + MOST_PROCESSES];
        check(unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                list.as_mut_ptr().cast(),
                size_of_val(&list[..]) as u32,
                null_mut(),
            )
        })?;
        let count = (list[0] as u64 >> 32) as usize;
        Ok(list[1..=count].iter().map(|id| *id as u32).collect())
    }
}

fn check(ok: i32) -> Result<()> {
    if ok == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}
