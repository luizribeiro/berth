use std::{
    collections::VecDeque,
    time::{Instant, SystemTime},
};

use crate::{
    metrics::WINDOW,
    model::{Activity, Fleet, Guest, Host, Pool, Process, Usage},
};

const GIB: u64 = 1 << 30;
const MIB: f64 = (1 << 20) as f64;

type Workload = (&'static str, &'static str, &'static str, u16, u64, f64);

const FERRUM: &[Workload] = &[
    ("builder-arm", "ci", "rustc", 10, 24, 630.0),
    ("nix-cache", "infra", "nix-daemon", 4, 8, 127.0),
    ("staging", "web", "node", 2, 4, 44.0),
    ("registry", "infra", "registry", 2, 4, 17.0),
];

const ATTIC: &[Workload] = &[
    ("transcode", "media", "ffmpeg", 8, 12, 550.0),
    ("minecraft", "games", "java", 6, 16, 252.0),
    ("photos", "media", "immich", 4, 8, 114.0),
    ("library", "media", "jellyfin", 2, 6, 41.0),
];

const BASEMENT: &[Workload] = &[
    ("postgres", "prod", "postgres", 8, 64, 284.0),
    ("search", "prod", "meilisearch", 8, 32, 143.0),
    ("api-01", "prod", "gunicorn", 4, 8, 67.0),
    ("gateway", "infra", "caddy", 2, 4, 12.0),
];

const STUDIO: &[Workload] = &[
    ("metrics", "ops", "prometheus", 4, 8, 110.0),
    ("grafana", "ops", "grafana", 2, 4, 16.0),
    ("dns", "infra", "unbound", 1, 1, 3.0),
];

fn wave(t: f64, seed: f64) -> f64 {
    let x = t + 37.0 * seed;
    0.90 + 0.34 * (x / 5.4).sin() + 0.26 * (x / 2.7).cos() + 0.16 * (x / 1.4).sin()
}

fn guest(tick: u64, id: u32, mac: bool, job: Workload) -> Guest {
    let (name, project, command, cores, ram, load) = job;
    let seed = f64::from(id);
    let t = tick as f64;
    let cpu = |s| (load * wave(s, seed)).min(100.0 * f64::from(cores));
    let allocated = ram * GIB;
    let memory = (allocated as f64 * (0.62 + 0.22 * (t / 22.0 + seed / 10.0).sin())) as u64;
    let hvf = name == "staging";
    let process = |pid, cmd: &str, fraction| Process {
        name: cmd.into(),
        pid,
        ppid: 1,
        uid: if pid == 311 { 0 } else { 1000 },
        cpu: Some(cpu(t) * fraction),
        rss: (memory as f64 * fraction) as u64,
    };
    Guest {
        name: name.into(),
        id: format!("demo-{id}"),
        project: project.into(),
        backend: match (mac, hvf) {
            (true, true) => "QEMU/HVF",
            (true, false) => "VZ",
            _ => "QEMU/KVM",
        }
        .into(),
        phase: "running".into(),
        agent: if hvf { "absent" } else { "ready" }.into(),
        vcpus: Some(cores),
        allocated: Some(allocated),
        usage: Usage {
            cpu: Some(cpu(t)),
            memory: Some(memory),
            read: Some(load * wave(t, seed / 10.0).powi(3) * 0.09 * MIB),
            write: Some(load * wave(t, seed + 4.0).powi(3) * 0.04 * MIB),
            history: (0..WINDOW).rev().map(|n| Some(cpu(t - n as f64))).collect(),
            ..Usage::default()
        },
        processes: (!hvf).then(|| {
            vec![
                process(1834 + id * 71, command, 0.84),
                process(311, "journald", 0.003),
            ]
        }),
        process_error: hvf.then(|| "Guest agent unavailable".into()),
        ..Guest::default()
    }
}

pub fn frame(tick: u64) -> Fleet {
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64;
    let machines = [
        ("ferrum", "macOS arm64", 16, 64, 613, "start", FERRUM),
        ("attic", "Linux x86_64", 12, 64, 891, "backup", ATTIC),
        ("basement", "Linux x86_64", 24, 128, 742, "clone", BASEMENT),
        ("studio", "macOS arm64", 10, 32, 227, "restart", STUDIO),
    ];

    let mut fleet = Fleet::default();
    for (index, &(name, platform, threads, ram, disk, action, jobs)) in machines.iter().enumerate()
    {
        let mac = platform.starts_with("macOS");
        let mut guests: Vec<_> = jobs
            .iter()
            .enumerate()
            .map(|(i, job)| guest(tick, (10 * index + i) as u32, mac, *job))
            .collect();
        let sum = |field: fn(&Usage) -> Option<f64>| {
            guests.iter().filter_map(|g| field(&g.usage)).sum::<f64>()
        };
        let history = (0..WINDOW)
            .map(|i| {
                let busy = guests
                    .iter()
                    .filter_map(|g| g.usage.history[i])
                    .sum::<f64>();
                Some((4.0 + busy / f64::from(threads)).min(100.0))
            })
            .collect::<VecDeque<_>>();
        let used = guests.iter().filter_map(|g| g.usage.memory).sum::<u64>() + ram * GIB / 8;
        let read = (!mac).then(|| sum(|u| u.read));
        let write = (!mac).then(|| sum(|u| u.write));
        // VZ workloads contribute to host totals, but the helper runs outside the VM process.
        for vm in &mut guests {
            if vm.backend == "VZ" {
                vm.usage = Usage::default();
            }
        }
        let traffic = wave(tick as f64, index as f64 / 5.0).powi(3) * MIB;
        let pool_used = disk * GIB;
        fleet.hosts.push(Host {
            name: name.into(),
            platform: platform.into(),
            threads: Some(threads),
            status: "online".into(),
            path: if name == "studio" { "relay" } else { "direct" }.into(),
            seen: Some(Instant::now()),
            total: Some(ram * GIB),
            usage: Usage {
                cpu: history.back().copied().flatten(),
                memory: Some(used),
                read,
                write,
                rx: Some(traffic * 6.0),
                tx: Some(traffic * 3.0),
                history,
            },
            pools: vec![Pool {
                name: "default".into(),
                total: 1024 * GIB,
                used: pool_used,
                free: 1024 * GIB - pool_used,
                ..Pool::default()
            }],
            events: vec![Activity {
                action: action.into(),
                state: "succeeded".into(),
                target: guests[0].name.clone(),
                at: now.saturating_sub((tick % 112 + 47 * index as u64) * 1000),
            }],
            guests,
            ..Host::default()
        });
    }
    fleet.hosts.push(Host {
        name: "garage".into(),
        platform: "Linux arm64".into(),
        status: "offline".into(),
        problem: Some("Node unreachable".into()),
        ..Host::default()
    });
    fleet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Summary;

    #[test]
    fn macs_report_host_load_and_only_hvf_has_vm_counters() {
        let fleet = frame(120);
        let summary = Summary::of(&fleet);
        assert_eq!(
            (
                summary.cpu.count,
                summary.memory.count,
                summary.network.count
            ),
            (4, 4, 4)
        );
        assert_eq!(summary.disk.count, 2);
        let mut backends = (0, 0);
        for host in fleet
            .hosts
            .iter()
            .filter(|h| h.platform.starts_with("macOS"))
        {
            assert!(host.usage.read.is_none() && host.usage.write.is_none());
            assert!(host.usage.cpu.is_some_and(|cpu| cpu > 4.0));
            for vm in &host.guests {
                let u = &vm.usage;
                if vm.backend == "VZ" {
                    backends.0 += 1;
                    assert!(u.cpu.is_none() && u.memory.is_none() && u.history.is_empty());
                    assert!(u.read.is_none() && u.write.is_none());
                    assert!(vm.allocated.is_some() && vm.processes.is_some());
                } else {
                    backends.1 += 1;
                    assert_eq!(vm.backend, "QEMU/HVF");
                    assert!(u.cpu.is_some() && u.memory.is_some());
                    assert!(u.read.is_some() && u.write.is_some());
                }
            }
        }
        assert_eq!(backends, (6, 1));
    }
}
