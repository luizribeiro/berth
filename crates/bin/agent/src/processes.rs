use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use roost_types::{GuestProcess, ProcessSnapshot};
use rustix::{
    fs::{Mode, OFlags, openat},
    param::{clock_ticks_per_second, page_size},
};

use crate::report::uptime_ms;

pub fn gather() -> io::Result<ProcessSnapshot> {
    let mut processes = Vec::new();
    let mut truncated = false;
    let hz = clock_ticks_per_second();
    let page = page_size() as u64;
    let dirs = fs::read_dir("/proc")?;
    let mut remaining = ProcessSnapshot::MAX;
    for dir in dirs {
        let dir = dir?;
        let Some(pid) = dir.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if remaining == 0 {
            truncated = true;
            break;
        }
        // A task can exit between the directory listing and opening stat. Failed reads
        // count against the budget too, so churn in the guest cannot extend a sample.
        remaining -= 1;
        if let Some(process) = read(&dir.path(), pid, hz, page) {
            processes.push(process);
        } else {
            truncated = true;
        }
    }
    let uptime_ms = uptime_ms(&fs::read_to_string("/proc/uptime")?);
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned();
    Ok(ProcessSnapshot {
        boot_id,
        uptime_ms,
        truncated,
        processes,
    })
}

fn read(dir: &Path, pid: u32, hz: u64, page: u64) -> Option<GuestProcess> {
    // The directory descriptor keeps a reused PID from pairing one task's CPU time
    // with a different task's user ID.
    let dir = File::open(dir).ok()?;
    let field = |name: &str| {
        let fd = openat(&dir, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?;
        let mut bytes = Vec::new();
        File::from(fd).take(8192).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    };
    let stat = field("stat")?;
    let status = field("status")?;
    let status = String::from_utf8_lossy(&status);
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()?;
    parse(&String::from_utf8_lossy(&stat), pid, uid, hz, page)
}

fn parse(stat: &str, pid: u32, uid: u32, hz: u64, page: u64) -> Option<GuestProcess> {
    // comm can contain whitespace, newlines and parentheses. Numeric fields begin after its last ')'.
    let (_, tail) = stat.split_once('(')?;
    let (name, tail) = tail.rsplit_once(')')?;
    let mut fields = tail.split_ascii_whitespace();
    let ppid = fields.nth(1)?.parse().ok()?;
    let user: u64 = fields.nth(9)?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    let start_ticks = fields.nth(6)?.parse().ok()?;
    let rss: u64 = fields.nth(1)?.parse().ok()?;
    let cpu_usec = u128::from(user.checked_add(system)?) * 1_000_000 / u128::from(hz);
    Some(GuestProcess {
        pid,
        ppid,
        uid,
        name: name.to_owned(),
        start_ticks,
        cpu_usec: cpu_usec.try_into().ok()?,
        rss_bytes: rss.checked_mul(page)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unusual_task_names_cannot_shift_the_fields() {
        let stat =
            "42 (a (b)\n c) S 17 5 6 7 8 9 10 11 12 13 100 20 16 17 18 19 20 21 730 23 135 25";
        let process = parse(stat, 42, 1000, 100, 16384).unwrap();
        assert_eq!(process.name, "a (b)\n c");
        assert_eq!(process.ppid, 17);
        assert_eq!(process.cpu_usec, 1_200_000);
        assert_eq!(process.start_ticks, 730);
        assert_eq!(process.rss_bytes, 135 * 16384);
        assert!(parse("42 (gone", 42, 1, 100, 4096).is_none());
    }
}
