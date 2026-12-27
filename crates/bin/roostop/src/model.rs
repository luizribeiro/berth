use std::{collections::VecDeque, time::Instant};

#[derive(Default, Clone)]
pub struct Fleet {
    pub hosts: Vec<Host>,
    pub missing: usize,
    pub problem: Option<String>,
}

#[derive(Clone, Default)]
pub struct Host {
    pub name: String,
    pub platform: String,
    pub threads: Option<u16>,
    pub status: String,
    pub problem: Option<String>,
    pub path: String,
    pub seen: Option<Instant>,
    pub usage: Usage,
    pub total: Option<u64>,
    pub guests: Vec<Guest>,
    pub pools: Vec<Pool>,
    pub events: Vec<Activity>,
}

#[derive(Clone, Default)]
pub struct Usage {
    pub cpu: Option<f64>,
    pub memory: Option<u64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub rx: Option<f64>,
    pub tx: Option<f64>,
    pub history: VecDeque<Option<f64>>,
}

#[derive(Clone, Default)]
pub struct Guest {
    pub id: String,
    pub name: String,
    pub project: String,
    pub backend: String,
    pub phase: String,
    pub agent: String,
    pub vcpus: Option<u16>,
    pub allocated: Option<u64>,
    pub usage: Usage,
    pub processes: Option<Vec<Process>>,
    pub truncated: bool,
    pub process_error: Option<String>,
}

#[derive(Clone, Default)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub name: String,
    pub cpu: Option<f64>,
    pub rss: u64,
}

#[derive(Clone, Default)]
pub struct Pool {
    pub name: String,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub problem: Option<String>,
}

#[derive(Clone, Default)]
pub struct Activity {
    pub at: u64,
    pub action: String,
    pub state: String,
    pub target: String,
}

impl Fleet {
    pub fn total_nodes(&self) -> usize {
        self.hosts.len() + self.missing
    }

    pub fn same_visibility(&self, other: &Self) -> bool {
        self.missing == other.missing
            && self.hosts.len() == other.hosts.len()
            && self.hosts.iter().zip(&other.hosts).all(|(a, b)| {
                a.name == b.name
                    && a.platform == b.platform
                    && a.status == b.status
                    && a.usage.memory.is_some() == b.usage.memory.is_some()
                    && a.guests.len() == b.guests.len()
                    && a.guests.iter().zip(&b.guests).all(|(g, h)| {
                        g.id == h.id && g.processes.is_some() == h.processes.is_some()
                    })
                    && a.pools
                        .iter()
                        .map(|p| &p.name)
                        .eq(b.pools.iter().map(|p| &p.name))
                    && a.events
                        .iter()
                        .map(|e| &e.target)
                        .eq(b.events.iter().map(|e| &e.target))
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inspection {
    Off,
    Fleet,
    Guest { host: String, id: String },
}

impl Inspection {
    pub fn includes(&self, host: &str, id: &str) -> bool {
        match self {
            Self::Off => false,
            Self::Fleet => true,
            Self::Guest { host: name, id: vm } => host == name && id == vm,
        }
    }
}
