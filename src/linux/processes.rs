//! What /proc tells about the living processes.

use std::fs;

struct Entry {
    id: i32,
    parent: i32,
    state: char,
}

/// Everything that a process started, directly or through others. Parents come before their children.
pub fn descendants(ancestor: u32) -> Vec<i32> {
    let mut left = living();
    let mut family = vec![ancestor as i32];
    let mut next = 0;
    while next < family.len() {
        let parent = family[next];
        family.extend(
            left.extract_if(.., |entry| entry.parent == parent)
                .map(|entry| entry.id),
        );
        next += 1;
    }
    family.split_off(1)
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

pub fn is_stopped_or_gone(id: i32) -> bool {
    read(id).is_none_or(|entry| entry.state == 'T')
}

fn living() -> Vec<Entry> {
    let Ok(folder) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    folder
        .filter_map(|entry| read(entry.ok()?.file_name().to_str()?.parse().ok()?))
        .collect()
}

/// None if the process is dead.
fn read(id: i32) -> Option<Entry> {
    let stat = fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
    // The program's name comes before these fields, in brackets, and may hold anything.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    let parent = fields.next()?.parse().ok()?;
    (!matches!(state, 'Z' | 'X')).then_some(Entry { id, parent, state })
}
