//! What /proc tells about the living processes.

use std::collections::HashSet;
use std::fs;

struct Entry {
    id: i32,
    parent: i32,
}

/// Everything that a process started, directly or through others.
pub fn descendants(ancestor: u32) -> Vec<i32> {
    let all = living();
    let mut found = HashSet::from([ancestor as i32]);
    loop {
        let children: Vec<i32> = all
            .iter()
            .filter(|entry| found.contains(&entry.parent) && !found.contains(&entry.id))
            .map(|entry| entry.id)
            .collect();
        if children.is_empty() {
            found.remove(&(ancestor as i32));
            return found.into_iter().collect();
        }
        found.extend(children);
    }
}

/// The processes with this text in the environment they were started with.
pub fn marked(marker: &str) -> Vec<i32> {
    let has_marker = |id: &i32| {
        fs::read(format!("/proc/{id}/environ"))
            .is_ok_and(|environment| environment.windows(marker.len()).any(|part| part == marker.as_bytes()))
    };
    living().iter().map(|entry| entry.id).filter(has_marker).collect()
}

pub fn first_argument_is(id: i32, argument: &str) -> bool {
    fs::read(format!("/proc/{id}/cmdline"))
        .is_ok_and(|words| words.split(|byte| *byte == 0).nth(1) == Some(argument.as_bytes()))
}

pub fn signal(ids: &[i32], signal: i32) {
    for id in ids {
        unsafe { libc::kill(*id, signal) };
    }
}

fn living() -> Vec<Entry> {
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
            let parent = fields.next()?.parse().ok()?;
            (!matches!(state, "Z" | "X")).then_some(Entry { id, parent })
        })
        .collect()
}
