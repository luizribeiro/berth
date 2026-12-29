use std::cmp::Ordering;

use iocraft::prelude::{Color, Weight};

use crate::{metrics::fresh, model::*, style::*};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Page {
    #[doc(alias = "roostop.overview")]
    #[default]
    Overview,
    #[doc(alias = "roostop.nodes")]
    Nodes,
    #[doc(alias = "roostop.vms")]
    Vms,
    #[doc(alias = "roostop.processes")]
    Processes,
    #[doc(alias = "roostop.storage")]
    Storage,
    #[doc(alias = "roostop.activity")]
    Activity,
}

impl Page {
    pub fn groupable(self) -> bool {
        matches!(self, Self::Vms | Self::Overview | Self::Processes)
    }
}

pub const PAGES: [(Page, &str); 6] = [
    (Page::Overview, "Overview"),
    (Page::Nodes, "Nodes"),
    (Page::Vms, "VMs"),
    (Page::Processes, "Processes"),
    (Page::Storage, "Storage"),
    (Page::Activity, "Activity"),
];

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Sort {
    #[default]
    Cpu,
    Memory,
    Io,
    Name,
}

#[derive(Clone, Copy)]
pub enum Item<'a> {
    Node,
    Vm(&'a Guest),
    Process(&'a Guest, &'a Process),
    Pool(&'a Pool),
    Event(&'a Activity),
}

#[derive(Clone, Copy)]
pub struct Row<'a> {
    pub host: &'a Host,
    pub item: Item<'a>,
}

impl Row<'_> {
    pub fn name(&self) -> &str {
        match self.item {
            Item::Node => &self.host.name,
            Item::Vm(g) => &g.name,
            Item::Process(_, p) => &p.name,
            Item::Pool(p) => &p.name,
            Item::Event(e) => &e.target,
        }
    }

    pub fn matches(&self, q: &str) -> bool {
        let has = |s: &str| s.to_lowercase().contains(q);
        q.is_empty()
            || has(self.name())
            || has(&self.host.name)
            || match self.item {
                Item::Node => has(&self.host.platform) || has(&self.host.status),
                Item::Vm(g) => has(&g.project) || has(&g.backend) || has(&g.phase),
                Item::Process(g, p) => has(&g.name) || has(&g.project) || has(&p.pid.to_string()),
                Item::Event(e) => has(&e.action) || has(&e.state),
                Item::Pool(_) => false,
            }
    }

    fn measure(&self, sort: Sort) -> Option<f64> {
        if !fresh(self.host) {
            return None;
        }
        let u = match self.item {
            Item::Node => &self.host.usage,
            Item::Vm(g) => &g.usage,
            Item::Process(_, p) => {
                return if sort == Sort::Memory {
                    Some(p.rss as f64)
                } else {
                    p.cpu
                };
            }
            Item::Pool(p) => return fraction(Some(p.used), Some(p.total)),
            Item::Event(e) => return Some(e.at as f64),
        };
        match sort {
            Sort::Cpu => u.cpu,
            Sort::Memory => u.memory.map(|v| v as f64),
            Sort::Io => Some(u.read? + u.write?),
            Sort::Name => None,
        }
    }

    fn group(&self) -> (&str, &str) {
        let guest = match self.item {
            Item::Process(g, _) => g.name.as_str(),
            _ => "",
        };
        (&self.host.name, guest)
    }

    pub fn compare(&self, b: &Self, sort: Sort, grouped: bool) -> Ordering {
        if grouped {
            let order = self.group().cmp(&b.group());
            if order != Ordering::Equal {
                return order;
            }
        }
        let name = || {
            self.name()
                .cmp(b.name())
                .then(self.host.name.cmp(&b.host.name))
        };
        if sort == Sort::Name {
            return name();
        }
        b.measure(sort)
            .partial_cmp(&self.measure(sort))
            .unwrap_or(Ordering::Equal)
            .then_with(name)
    }

    pub fn detail(&self) -> String {
        match self.item {
            Item::Node => self.host.problem.clone().unwrap_or_else(|| {
                format!(
                    "{}   {}   {} threads   {}   {} VMs",
                    self.name(),
                    self.host.platform,
                    number(self.host.threads),
                    self.host.path,
                    self.host.guests.len()
                )
            }),
            Item::Vm(g) => format!(
                "{} / {}   {}   {} vCPU   {} allocated   agent {}   {}",
                self.host.name,
                g.name,
                g.backend,
                number(g.vcpus),
                bytes(g.allocated),
                g.agent,
                g.process_error.as_deref().unwrap_or(&g.phase)
            ),
            Item::Process(g, p) => format!(
                "{} / {}   {}   PID {}   parent {}   UID {}   RSS {}",
                self.host.name,
                g.name,
                p.name,
                p.pid,
                p.ppid,
                p.uid,
                bytes(Some(p.rss))
            ),
            Item::Pool(p) => p.problem.clone().unwrap_or_else(|| {
                format!(
                    "{} / {}   {} free of {}",
                    self.host.name,
                    p.name,
                    bytes(Some(p.free)),
                    bytes(Some(p.total))
                )
            }),
            Item::Event(e) => format!(
                "{}   {}   {}   {}",
                self.host.name, e.action, e.target, e.state
            ),
        }
    }
}

fn bytes(n: Option<u64>) -> String {
    size(n.map(|v| v as f64))
}
fn number(n: Option<u16>) -> String {
    n.map(|v| v.to_string()).unwrap_or_else(|| "—".into())
}
fn fraction(used: Option<u64>, total: Option<u64>) -> Option<f64> {
    let total = total?;
    (total != 0).then_some(100. * used? as f64 / total as f64)
}

fn status_color(s: &str) -> Color {
    match s {
        "online" | "running" | "succeeded" | "ready" => Color::DarkGreen,
        "offline" | "failed" | "lost" => RED,
        "paused" | "starting" | "stale" | "partial" => GOLD,
        _ => DIM,
    }
}

#[derive(Clone, Copy)]
enum Column {
    Name,
    Host,
    Platform,
    Count,
    Threads,
    State,
    Project,
    Backend,
    Trend,
    Cpu,
    Memory,
    Allocated,
    Read,
    Write,
    Path,
    Vm,
    Pid,
    Uid,
    Used,
    Total,
    Free,
    Usage,
    Time,
    Action,
}

impl Column {
    fn expands(self) -> bool {
        use Column::*;
        matches!(self, Name | Host | Trend | Usage | Vm | Platform | Project)
    }

    fn heading(self, page: Page, title: &str) -> &str {
        use Column::*;
        match self {
            Name => title,
            Host => "NODE",
            Platform => "PLATFORM",
            Count => "VMs",
            Threads => "THR",
            State => "STATE",
            Project => "PROJECT",
            Backend => "BACKEND",
            Trend => "CPU HISTORY",
            Cpu => "CPU",
            Memory => {
                if page == Page::Processes {
                    "RSS"
                } else {
                    "MEMORY"
                }
            }
            Allocated => "ALLOC",
            Read => "READ/s",
            Write => "WRITE/s",
            Path => "PATH",
            Vm => "VM",
            Pid => "PID",
            Uid => "UID",
            Used => "USED",
            Total => "TOTAL",
            Free => "FREE",
            Usage => "CAPACITY",
            Time => "UTC",
            Action => "ACTION",
        }
    }
    fn right(self) -> bool {
        use Column::*;
        matches!(
            self,
            Count
                | Threads
                | Cpu
                | Memory
                | Allocated
                | Read
                | Write
                | Pid
                | Uid
                | Used
                | Total
                | Free
        )
    }
    fn draw(self, l: &mut Line, w: usize, row: Row<'_>) {
        use Column::*;
        let h = row.host;
        let live = fresh(h);
        let vm = match row.item {
            Item::Vm(g) | Item::Process(g, _) => Some(g),
            _ => None,
        };
        let u = vm.map_or(&h.usage, |g| &g.usage);
        let state = if !live && h.status == "online" {
            "stale"
        } else {
            &h.status
        };
        let (color, value) = match (self, row.item) {
            (Name, _) => (if live { TEXT } else { DIM }, row.name().into()),
            (Host, _) => (TEXT, h.name.clone()),
            (Platform, _) => (DIM, h.platform.clone()),
            (Count, _) if live => (TEXT, h.guests.len().to_string()),
            (Threads, _) => (TEXT, number(h.threads)),
            (Path, _) => (DIM, h.path.clone()),
            (State, _) if !live => (status_color(state), state.to_owned()),
            (State, Item::Node) if h.problem.is_some() => (GOLD, "partial".into()),
            (State, Item::Node) => (status_color(state), state.to_owned()),
            (State, Item::Vm(g)) => (status_color(&g.phase), g.phase.clone()),
            (State, Item::Event(e)) => (status_color(&e.state), e.state.clone()),
            (State, Item::Pool(p)) => {
                if p.problem.is_some() {
                    (RED, "error".into())
                } else {
                    (CPU, "online".into())
                }
            }
            (Backend, Item::Vm(g)) => (DIM, g.backend.clone()),
            (Project, Item::Vm(g)) => (DIM, g.project.clone()),
            (Allocated, Item::Vm(g)) => (DIM, bytes(g.allocated)),
            (Vm, Item::Process(g, _)) => (TEXT, g.name.clone()),
            (Pid, Item::Process(_, p)) => (DIM, p.pid.to_string()),
            (Uid, Item::Process(_, p)) => (DIM, p.uid.to_string()),
            (Time, Item::Event(e)) => {
                let t = e.at / 1000;
                (
                    DIM,
                    format!("{:02}:{:02}:{:02}", t / 3600 % 24, t / 60 % 60, t % 60),
                )
            }
            (Action, Item::Event(e)) => (TEXT, e.action.clone()),
            _ if !live => (DIM, "—".into()),
            (Trend, _) => {
                let max = vm.map_or(100., |g| f64::from(g.vcpus.unwrap_or(1).max(1)) * 100.);
                (CPU, spark(&u.history, w, max))
            }
            (Cpu, _) => (CPU, pct(row.measure(Sort::Cpu))),
            (Memory, _) => {
                let used = row.measure(Sort::Memory);
                if w >= 16 {
                    meter(l, w - 7, fraction(u.memory, h.total), BLUE);
                    l.field(7, BLUE, size(used), true);
                    return;
                }
                (BLUE, size(used))
            }
            (Read, _) => (LILAC, size(u.read)),
            (Write, _) => (LILAC, size(u.write)),
            (_, Item::Pool(p)) if p.problem.is_some() => (DIM, "—".into()),
            (Used, Item::Pool(p)) => (BLUE, bytes(Some(p.used))),
            (Total, Item::Pool(p)) => (TEXT, bytes(Some(p.total))),
            (Free, Item::Pool(p)) => (CPU, bytes(Some(p.free))),
            (Usage, Item::Pool(p)) => {
                let ratio = fraction(Some(p.used), Some(p.total));
                meter(l, w - 7, ratio, BLUE);
                l.field(7, TEXT, pct(ratio), true);
                return;
            }
            _ => (DIM, "—".into()),
        };
        l.field(
            w,
            if value == "—" { DIM } else { color },
            value,
            self.right(),
        );
    }
}

pub struct Table {
    page: Page,
    columns: Vec<(Column, usize)>,
}

impl Table {
    pub fn new(page: Page, width: usize) -> Self {
        use Column::*;
        let options: &[(Column, usize, usize)] = match page {
            Page::Nodes => &[
                (Name, 12, 0),
                (Platform, 14, 77),
                (Threads, 4, 109),
                (Count, 4, 52),
                (Trend, 13, 96),
                (Cpu, 7, 0),
                (Memory, if width >= 77 { 17 } else { 7 }, 0),
                (Path, 7, 119),
                (State, 10, 0),
            ],
            Page::Vms | Page::Overview => &[
                (Name, 12, 0),
                (Host, 11, 55),
                (Project, 10, 103),
                (Backend, 10, 89),
                (Trend, 13, 122),
                (Cpu, 7, 0),
                (Memory, 7, 0),
                (Allocated, 7, 79),
                (Read, 7, 69),
                (Write, 7, 69),
                (State, 9, 0),
            ],
            Page::Processes => &[
                (Name, 12, 0),
                (Pid, 7, 0),
                (Uid, 7, 74),
                (Vm, 14, 0),
                (Host, 13, 64),
                (Cpu, 7, 0),
                (Memory, 7, 0),
            ],
            Page::Storage => &[
                (Name, 12, 0),
                (Host, 12, 0),
                (Usage, 18, 79),
                (Used, 7, 0),
                (Free, 7, 0),
                (Total, 7, 60),
                (State, 8, 69),
            ],
            Page::Activity => &[
                (Time, 8, 0),
                (Host, 13, 55),
                (Action, 14, 0),
                (Name, 12, 0),
                (State, 11, 0),
            ],
        };
        let mut cols: Vec<_> = options
            .iter()
            .filter(|(_, _, min)| width >= *min)
            .map(|&(c, w, _)| (c, w))
            .collect();
        let available = width - 3;
        let mut used: usize = cols.iter().map(|(_, w)| w + 1).sum();
        let mut slots = cols.iter().filter(|(c, _)| c.expands()).count();
        let mut extra = available.saturating_sub(used);
        for (c, w) in &mut cols {
            if c.expands() {
                let add = extra / slots;
                *w += add;
                extra -= add;
                slots -= 1;
            }
        }
        while used > available {
            let Some((_, w)) = cols.iter_mut().max_by_key(|(_, w)| *w) else {
                break;
            };
            *w -= 1;
            used -= 1;
        }
        Self {
            page,
            columns: cols,
        }
    }
    pub fn header(&self, title: &str, sort: Option<Sort>) -> Line {
        let mut l = Line::default();
        l.pad(3);
        for &(c, w) in &self.columns {
            let sorted = matches!(
                (c, sort),
                (Column::Cpu, Some(Sort::Cpu))
                    | (Column::Memory, Some(Sort::Memory))
                    | (Column::Name, Some(Sort::Name))
                    | (Column::Read | Column::Write, Some(Sort::Io))
            );
            let text = c.heading(self.page, title);
            let label = if sorted {
                format!(
                    "{text}{}",
                    if sort == Some(Sort::Name) {
                        "↑"
                    } else {
                        "↓"
                    }
                )
            } else {
                text.into()
            };
            l.field(w, if sorted { CPU } else { DIM }, label, c.right())
                .pad(1);
        }
        for part in &mut l.parts {
            part.weight = Weight::Bold;
        }
        l
    }
    pub fn line(&self, row: Row<'_>, selected: bool, branch: Option<&str>) -> Line {
        let mut l = Line::default();
        let state = match row.item {
            Item::Vm(g) => &g.phase,
            _ => &row.host.status,
        };
        l.add(CPU, if selected { "▌" } else { " " });
        if let Some(branch) = branch {
            l.add(DIM, branch);
        } else if matches!(row.item, Item::Node | Item::Vm(_)) {
            l.add(status_color(state), "●");
        } else {
            l.pad(1);
        }
        l.pad(1);
        for &(c, w) in &self.columns {
            c.draw(&mut l, w, row);
            l.pad(1);
        }
        l
    }
}
