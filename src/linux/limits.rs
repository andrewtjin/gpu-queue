//! A job gets the umask and the resource limits of the command that queued it. The runner has those of
//! whichever command started it, so they travel with the job's saved environment.

use crate::store::Environment;
use std::env;
use std::os::unix::process::CommandExt;
use std::process::Command;

const UMASK: &str = "GPU_QUEUE_UMASK";
const LIMITS: &str = "GPU_QUEUE_LIMITS";
/// Linux numbers its limits from 0.
const RESOURCES: std::ops::Range<libc::rlim_t> = 0..16;

/// Adds those of this process to the environment that is saved for its job.
pub fn note(environment: &mut Environment) {
    // It can only be read by setting it.
    let mask = unsafe { libc::umask(0o077) };
    unsafe { libc::umask(mask) };
    environment.insert(UMASK.into(), mask.to_string());
    let limits: Vec<String> = RESOURCES
        .filter_map(|resource| {
            let limit = get(resource)?;
            Some(format!("{resource} {} {}", limit.rlim_cur, limit.rlim_max))
        })
        .collect();
    environment.insert(LIMITS.into(), limits.join(","));
}

/// Has `job` start with what this process's environment notes, and without the notes.
pub fn give(job: &mut Command) {
    let mask: Option<libc::mode_t> = env::var(UMASK).ok().and_then(|mask| mask.parse().ok());
    let limits: Vec<[libc::rlim_t; 3]> = env::var(LIMITS)
        .unwrap_or_default()
        .split(',')
        .filter_map(|limit| {
            let numbers: Vec<libc::rlim_t> = limit.split(' ').map(str::parse).collect::<Result<_, _>>().ok()?;
            numbers.try_into().ok()
        })
        .collect();
    job.env_remove(UMASK).env_remove(LIMITS);
    unsafe {
        job.pre_exec(move || {
            if let Some(mask) = mask {
                libc::umask(mask);
            }
            for &[resource, soft, hard] in &limits {
                // Only root can go above the most that the runner may have.
                if let Some(most) = get(resource) {
                    let hard = hard.min(most.rlim_max);
                    let limit = libc::rlimit {
                        rlim_cur: soft.min(hard),
                        rlim_max: hard,
                    };
                    libc::setrlimit(resource as _, &limit);
                }
            }
            Ok(())
        })
    };
}

fn get(resource: libc::rlim_t) -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    (unsafe { libc::getrlimit(resource as _, &mut limit) } == 0).then_some(limit)
}
