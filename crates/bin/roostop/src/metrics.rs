use std::collections::VecDeque;

use crate::model::{Fleet, Host};

pub const WINDOW: usize = 120;

pub fn fresh(host: &Host) -> bool {
    host.seen.is_some() && !matches!(host.status.as_str(), "offline" | "stale")
}

#[derive(Default, Clone, Copy)]
pub struct Metric {
    pub value: Option<f64>,
    pub count: usize,
}

#[derive(Clone, Default)]
pub struct Summary {
    pub cpu: Metric,
    pub memory: Metric,
    pub used: f64,
    pub capacity: f64,
    pub threads: u64,
    pub disk: Metric,
    pub network: Metric,
    pub read: f64,
    pub rx: f64,
    pub online: usize,
    pub running: usize,
    pub guests: usize,
}

impl Metric {
    fn add(&mut self, value: f64) {
        self.value = Some(self.value.unwrap_or_default() + value);
        self.count += 1;
    }
}

impl Summary {
    pub fn of(fleet: &Fleet) -> Self {
        let mut s = Self::default();
        for host in fleet.hosts.iter().filter(|h| fresh(h)) {
            s.online += 1;
            s.guests += host.guests.len();
            s.running += host
                .guests
                .iter()
                .filter(|vm| vm.phase == "running")
                .count();
            let u = &host.usage;
            if let (Some(cpu), Some(n @ 1..)) = (u.cpu, host.threads) {
                s.cpu.add(cpu * f64::from(n));
                s.threads += u64::from(n);
            }
            if let (Some(used), Some(total @ 1..)) = (u.memory, host.total) {
                s.used += used as f64;
                s.capacity += total as f64;
                s.memory.count += 1;
            }
            if let (Some(r), Some(w)) = (u.read, u.write) {
                s.disk.add(r + w);
                s.read += r;
            }
            if let (Some(r), Some(w)) = (u.rx, u.tx) {
                s.network.add(r + w);
                s.rx += r;
            }
        }
        s.cpu.value = s.cpu.value.map(|v| v / s.threads as f64);
        if s.capacity > 0.0 {
            s.memory.value = Some(100.0 * s.used / s.capacity);
        }
        s
    }
}

#[derive(Default, Clone)]
pub struct History(pub VecDeque<Summary>);

impl History {
    pub fn push(&mut self, s: Summary) {
        if self.0.len() == WINDOW {
            self.0.pop_front();
        }
        self.0.push_back(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Usage;
    use std::time::Instant;

    #[test]
    fn aggregate_weights_by_capacity_and_excludes_missing_data() {
        let host = |threads, cpu, total, used| Host {
            seen: Some(Instant::now()),
            threads: Some(threads),
            total: Some(total),
            usage: Usage {
                cpu,
                memory: Some(used),
                ..Usage::default()
            },
            ..Host::default()
        };
        let mut offline = host(32, Some(90.), 32, 30);
        offline.seen = None;
        let s = Summary::of(&Fleet {
            hosts: vec![
                host(2, Some(100.), 2, 2),
                host(6, Some(0.), 8, 1),
                host(1, None, 2, 0),
                offline,
            ],
            ..Fleet::default()
        });
        assert_eq!(s.cpu.value, Some(25.));
        assert_eq!(s.memory.value, Some(25.));
        assert_eq!((s.online, s.cpu.count), (3, 2));
        assert_eq!(s.disk.value, None);
    }
}
