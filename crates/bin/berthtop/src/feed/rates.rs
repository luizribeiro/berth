use std::collections::BTreeMap;

use berth_api::{HostUsage, Telemetry, VmProcesses, VmUsage};
use berth_types::VmId;

use crate::model::{Host, Process, Usage};

fn delta(before: Option<u64>, now: Option<u64>) -> Option<f64> {
    now?.checked_sub(before?).map(|n| n as f64)
}

fn per_second(before: Option<u64>, now: Option<u64>, millis: u64) -> Option<f64> {
    if millis == 0 {
        return None;
    }
    Some(delta(before, now)? * 1000. / millis as f64)
}

fn cpu_percent(before: Option<u64>, now: Option<u64>, millis: u64) -> Option<f64> {
    // At 100% one thread consumes one million microseconds per second.
    Some(per_second(before, now, millis)? / 10_000.)
}

fn history(previous: &mut Usage, mut next: Usage, reset: bool) {
    if !reset {
        next.history = std::mem::take(&mut previous.history);
    }
    if next.history.len() >= crate::metrics::WINDOW {
        next.history.pop_front();
    }
    next.history.push_back(next.cpu);
    *previous = next;
}

fn host(usage: &mut Usage, before: &HostUsage, now: &HostUsage, ms: u64) {
    let busy = delta(before.cpu_busy, now.cpu_busy);
    let total = delta(before.cpu_total, now.cpu_total);
    let cpu = match (busy, total) {
        (Some(b), Some(t)) if t > 0. && b <= t && ms > 0 => Some(100. * b / t),
        _ => None,
    };
    let next = Usage {
        cpu,
        memory: now.memory_used_bytes,
        read: per_second(before.read_bytes, now.read_bytes, ms),
        write: per_second(before.write_bytes, now.write_bytes, ms),
        rx: per_second(before.rx_bytes, now.rx_bytes, ms),
        tx: per_second(before.tx_bytes, now.tx_bytes, ms),
        ..Usage::default()
    };
    history(usage, next, cpu.is_none());
}

fn guest(usage: &mut Usage, before: &VmUsage, now: &VmUsage, ms: u64) {
    let cpu = cpu_percent(before.cpu_usec, now.cpu_usec, ms);
    let next = Usage {
        cpu,
        memory: now.memory_bytes,
        read: per_second(before.read_bytes, now.read_bytes, ms),
        write: per_second(before.write_bytes, now.write_bytes, ms),
        ..Usage::default()
    };
    history(usage, next, cpu.is_none());
}

pub(super) fn apply(row: &mut Host, old: Option<&Telemetry>, new: &Telemetry) {
    let old = old.filter(|o| o.node == new.node && o.sampled_at < new.sampled_at);
    let ms = old.map_or(0, |o| new.sampled_at.0 - o.sampled_at.0);
    let was = old.and_then(|o| o.host.as_ref());
    if let Some(now) = &new.host {
        host(
            &mut row.usage,
            was.unwrap_or(&HostUsage::default()),
            now,
            ms,
        );
        row.total = now.memory_total_bytes;
    } else {
        row.usage = Usage::default();
        row.total = None;
    }
    for vm in &mut row.guests {
        if let Ok(id) = vm.id.parse::<VmId>()
            && let Some(now) = new.vms.get(&id)
        {
            // A fast restart can already have consumed more CPU than the previous run.
            let before = old
                .filter(|o| {
                    o.runs
                        .get(&id)
                        .is_some_and(|run| Some(run) == new.runs.get(&id))
                })
                .and_then(|o| o.vms.get(&id));
            guest(
                &mut vm.usage,
                before.unwrap_or(&VmUsage::default()),
                now,
                ms,
            );
        } else {
            vm.usage = Usage::default();
        }
    }
}

pub(super) fn processes(old: Option<&VmProcesses>, now: &VmProcesses) -> Vec<Process> {
    let old = old.filter(|o| {
        o.incarnation == now.incarnation
            && !o.boot_id.is_empty()
            && o.boot_id == now.boot_id
            && o.uptime_ms < now.uptime_ms
    });
    let ms = old.map_or(0, |o| now.uptime_ms - o.uptime_ms);
    // A PID can be reused even between two consecutive polls of the same guest.
    let previous: BTreeMap<_, _> = old
        .into_iter()
        .flat_map(|o| &o.processes)
        .map(|p| ((p.pid, p.start_ticks), p.cpu_usec))
        .collect();
    now.processes
        .iter()
        .map(|p| Process {
            name: p.name.clone(),
            pid: p.pid,
            uid: p.uid,
            ppid: p.ppid,
            rss: p.rss_bytes,
            cpu: cpu_percent(
                previous.get(&(p.pid, p.start_ticks)).copied(),
                Some(p.cpu_usec),
                ms,
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use berth_types::{GuestProcess, Incarnation, UnixMillis};

    use super::*;

    #[test]
    fn host_share_and_per_thread_usage_use_different_units() {
        let mut usage = Usage::default();
        let first = HostUsage {
            cpu_busy: Some(40),
            cpu_total: Some(100),
            rx_bytes: Some(100),
            ..HostUsage::default()
        };
        let next = HostUsage {
            cpu_busy: Some(50),
            cpu_total: Some(150),
            rx_bytes: Some(160),
            ..HostUsage::default()
        };
        host(&mut usage, &first, &next, 500);
        assert_eq!(usage.cpu, Some(20.));
        assert_eq!(usage.rx, Some(120.));
        assert_eq!(usage.tx, None);
        assert_eq!(cpu_percent(Some(0), Some(1_000_000), 500), Some(200.));
        assert_eq!(cpu_percent(Some(0), Some(0), 500), Some(0.));
        assert_eq!(cpu_percent(Some(1), Some(0), 500), None);
        assert_eq!(cpu_percent(Some(1), Some(1), 0), None);
    }

    #[test]
    fn history_is_bounded_and_restarts_with_the_counter() {
        let mut usage = Usage::default();
        let first = VmUsage {
            cpu_usec: Some(10),
            ..VmUsage::default()
        };
        let next = VmUsage {
            cpu_usec: Some(12),
            ..VmUsage::default()
        };
        for _ in 0..200 {
            guest(&mut usage, &first, &next, 1);
        }
        assert_eq!(usage.history.len(), 120);
        guest(&mut usage, &next, &first, 1);
        assert_eq!(usage.history.len(), 1);
        assert_eq!(usage.cpu, None);
    }

    #[test]
    fn pid_reuse_and_guest_reboots_discard_cpu_rates() {
        let first = VmProcesses {
            boot_id: "a".into(),
            incarnation: Incarnation::new(UnixMillis(0), [0; 10]),
            uptime_ms: 1200,
            truncated: false,
            processes: vec![GuestProcess {
                pid: 42,
                ppid: 1,
                uid: 1000,
                name: "build".into(),
                start_ticks: 10,
                cpu_usec: 1000,
                rss_bytes: 1024,
            }],
        };
        let mut next = first.clone();
        next.uptime_ms += 500;
        next.processes[0].cpu_usec += 250_000;
        assert_eq!(processes(Some(&first), &next)[0].cpu, Some(50.));
        next.processes[0].start_ticks += 1;
        assert_eq!(processes(Some(&first), &next)[0].cpu, None);
        next.processes[0].start_ticks -= 1;
        next.boot_id = "b".into();
        assert_eq!(processes(Some(&first), &next)[0].cpu, None);
        next.boot_id = "a".into();
        next.incarnation = Incarnation::new(UnixMillis(1), [0; 10]);
        assert_eq!(processes(Some(&first), &next)[0].cpu, None);
    }
}
