use iocraft::prelude::KeyCode;
use std::sync::Arc;

use crate::{
    charts,
    metrics::{History, Summary},
    model::*,
    rows::*,
    style::*,
};

#[derive(Default, Clone)]
struct Browse {
    page: Page,
    sort: Sort,
    cursor: usize,
    query: String,
    host: Option<String>,
    guest: Option<String>,
    tree: bool,
}

pub struct Ui {
    pub fleet: Arc<Fleet>,
    pub history: History,
    browse: Browse,
    back: Vec<Browse>,
    editing: bool,
    help: bool,
    pub paused: bool,
    label: String,
    demo: bool,
    pub exit: bool,
}

impl Ui {
    pub fn new(label: String, page: Page, demo: bool) -> Self {
        let mut history = History::default();
        if demo {
            for t in 0..crate::metrics::WINDOW as u64 {
                history.push(Summary::of(&crate::demo::frame(t)));
            }
        }
        Self {
            fleet: Arc::default(),
            history,
            browse: Browse {
                page,
                ..Browse::default()
            },
            back: vec![],
            editing: false,
            help: false,
            paused: false,
            label,
            demo,
            exit: false,
        }
    }

    pub fn update(&mut self, fleet: Arc<Fleet>) {
        if self.paused {
            // A freeze must not keep displaying data after an access change.
            if self.fleet.same_visibility(&fleet) {
                return;
            }
            self.paused = false;
        }
        let changed = self
            .fleet
            .hosts
            .iter()
            .map(|h| (&h.name, h.usage.cpu.is_some(), h.usage.memory.is_some()))
            .ne(fleet
                .hosts
                .iter()
                .map(|h| (&h.name, h.usage.cpu.is_some(), h.usage.memory.is_some())));
        if changed && !self.fleet.hosts.is_empty() {
            self.history.0.clear();
        }
        self.history.push(Summary::of(&fleet));
        self.fleet = fleet;
        if self
            .browse
            .host
            .as_ref()
            .is_some_and(|name| !self.fleet.hosts.iter().any(|h| h.name == *name))
        {
            self.browse = Browse::default();
            self.back.clear();
        }
        if self.browse.cursor > 0 {
            self.browse.cursor = self.browse.cursor.min(self.row_count().saturating_sub(1));
        }
    }

    pub fn inspection(&self) -> Inspection {
        if !self.processes() {
            return Inspection::Off;
        }
        match (&self.browse.host, &self.browse.guest) {
            (Some(host), Some(id)) => Inspection::Guest {
                host: host.clone(),
                id: id.clone(),
            },
            _ => Inspection::Fleet,
        }
    }

    pub fn processes(&self) -> bool {
        self.browse.page == Page::Processes
    }

    fn visit<'a>(&'a self, page: Page, mut visit: impl FnMut(Row<'a>)) {
        let b = &self.browse;
        let query = b.query.to_lowercase();
        for host in &self.fleet.hosts {
            if b.host.as_ref().is_some_and(|name| *name != host.name) {
                continue;
            }
            let mut push = |item| {
                let r = Row { host, item };
                if r.matches(&query) {
                    visit(r)
                }
            };
            match page {
                Page::Nodes => push(Item::Node),
                Page::Storage => {
                    for pool in &host.pools {
                        push(Item::Pool(pool))
                    }
                }
                Page::Activity => {
                    for e in &host.events {
                        push(Item::Event(e))
                    }
                }
                Page::Vms | Page::Overview => {
                    for vm in &host.guests {
                        push(Item::Vm(vm))
                    }
                }
                Page::Processes => {
                    for vm in &host.guests {
                        if b.guest.as_ref().is_some_and(|id| *id != vm.id) {
                            continue;
                        }
                        for p in vm.processes.iter().flatten() {
                            push(Item::Process(vm, p))
                        }
                    }
                }
            }
        }
    }

    fn row_count(&self) -> usize {
        let mut count = 0;
        self.visit(self.browse.page, |_| count += 1);
        count
    }

    fn rows(&self, page: Page) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        self.visit(page, |row| rows.push(row));
        let sort = match page {
            Page::Nodes if self.browse.page == Page::Overview => Sort::Name,
            Page::Activity | Page::Storage => Sort::Cpu,
            _ => self.browse.sort,
        };
        let grouped = self.browse.tree && page.groupable();
        rows.sort_by(|a, b| a.compare(b, sort, grouped));
        rows
    }

    fn drill(&mut self) {
        let rows = self.rows(self.browse.page);
        let Some(row) = rows.get(self.browse.cursor.min(rows.len().saturating_sub(1))) else {
            return;
        };
        let (page, guest) = match row.item {
            Item::Node => (Page::Vms, None),
            Item::Vm(g) => (Page::Processes, Some(g.id.clone())),
            _ => return,
        };
        let next = Browse {
            page,
            host: Some(row.host.name.clone()),
            guest,
            ..Browse::default()
        };
        self.back.push(std::mem::replace(&mut self.browse, next));
    }

    pub fn key(&mut self, code: KeyCode) {
        use KeyCode::*;
        let b = &mut self.browse;
        if self.editing {
            match code {
                Enter => self.editing = false,
                Esc => {
                    self.editing = false;
                    b.query.clear()
                }
                Backspace => {
                    b.query.pop();
                }
                Char(c) if b.query.len() < 160 && !c.is_control() => b.query.push(c),
                _ => {}
            }
            b.cursor = 0;
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        match code {
            Char('q') => self.exit = true,
            Char('?') => self.help = true,
            Char('/') => self.editing = true,
            Char(' ') => self.paused = !self.paused,
            Esc if !b.query.is_empty() => b.query.clear(),
            Esc | Left | Backspace => *b = self.back.pop().unwrap_or_default(),
            Char('1'..='6') | Tab | BackTab => {
                let index = match code {
                    Char(c) => c as usize - '1' as usize,
                    BackTab => (b.page as usize + 5) % 6,
                    _ => (b.page as usize + 1) % 6,
                };
                *b = Browse {
                    page: PAGES[index].0,
                    ..Browse::default()
                };
                self.back.clear()
            }
            Char('c' | 'm' | 'i' | 'n') => {
                b.sort = match code {
                    Char('m') => Sort::Memory,
                    Char('i') if b.page != Page::Processes => Sort::Io,
                    Char('n') => Sort::Name,
                    _ => Sort::Cpu,
                };
                b.cursor = 0
            }
            Char('t') if b.page.groupable() => {
                b.tree = !b.tree;
                b.cursor = 0;
            }
            Char('k') | Up => b.cursor = b.cursor.saturating_sub(1),
            PageUp => b.cursor = b.cursor.saturating_sub(10),
            Home => b.cursor = 0,
            Down | Char('j') | PageDown | End => {
                let cursor = b.cursor;
                let count = self.row_count();
                self.browse.cursor = count.saturating_sub(1).min(match code {
                    End => count,
                    PageDown => cursor + 10,
                    _ => cursor + 1,
                });
            }
            Right | Enter => self.drill(),
            _ => {}
        }
    }

    fn heading(&self, width: usize) -> Line {
        let mut l = Line::default();
        l.add(CPU, " ▂▅▇ ").bold(TEXT, "Roostop").pad(2);
        let total = self.fleet.total_nodes();
        let s = self.history.0.back().cloned().unwrap_or_default();
        let badge = if self.paused {
            "Ⅱ HOLD"
        } else if self.demo {
            "◆ DEMO"
        } else {
            "● LIVE"
        };
        let info = if width < 72 {
            format!("{}/{} nodes   {} VMs", s.online, total, s.running)
        } else {
            format!(
                "{}/{} nodes   {}/{} VMs running",
                s.online, total, s.running, s.guests
            )
        };
        if width > 70 {
            l.field((width - 56).min(30), BLUE, &self.label, false);
        }
        l.to(width.saturating_sub(11 + info.len()));
        l.add(if s.online < total { GOLD } else { TEXT }, info);
        l.to(width - 8)
            .bold(if self.paused { GOLD } else { CPU }, badge);
        l
    }

    fn tabs(&self, width: usize, show_charts: bool) -> Line {
        let mut l = Line::default();
        let gap = if width >= 84 { 3 } else { 1 };
        for (i, (p, label)) in PAGES.iter().enumerate() {
            let on = self.browse.page == *p;
            let label = if width < 67 {
                ["Home", "Nodes", "VMs", "Proc", "Disk", "Log"][i]
            } else {
                label
            };
            l.pad(gap)
                .add(if on { CPU } else { DIM }, format!("{} ", i + 1))
                .bold(if on { CPU } else { DIM }, label);
        }
        if show_charts && width > 103 {
            let n = self.history.0.len().min(charts::sample_width(width));
            l.to(width - 19).add(DIM, format!("Last {n:>3} samples"));
        }
        l
    }

    fn process_note(&self) -> String {
        let mut n = 0;
        let mut total = 0;
        let mut limited = 0;
        let mut error = None;
        for h in &self.fleet.hosts {
            for g in &h.guests {
                if self.browse.guest.as_ref().is_some_and(|id| *id != g.id) {
                    continue;
                }
                if self
                    .browse
                    .host
                    .as_ref()
                    .is_some_and(|name| *name != h.name)
                {
                    continue;
                }
                total += 1;
                n += usize::from(g.processes.is_some());
                limited += usize::from(g.truncated);
                if let Some(e) = &g.process_error {
                    error = Some(e.as_str());
                }
            }
        }
        let mut note = format!("Processes from {n}/{total} VMs");
        if limited > 0 {
            note.push_str(&format!("  ·  {limited} truncated"))
        }
        if let Some(e) = error {
            note.push_str(&format!("  ·  {e}"))
        }
        note
    }

    fn table(
        &self,
        lines: &mut Vec<Line>,
        page: Page,
        width: usize,
        limit: usize,
    ) -> Option<Row<'_>> {
        let active = page == self.browse.page;
        let rows = self.rows(page);
        let table = Table::new(page, width);
        let title = match page {
            Page::Overview | Page::Vms => "VMs",
            Page::Nodes => "NODES",
            Page::Storage => "POOLS",
            Page::Processes => "PROCESSES",
            Page::Activity => "TARGET",
        };
        let sort =
            (active && !matches!(page, Page::Storage | Page::Activity)).then_some(self.browse.sort);
        let label = if page == Page::Activity {
            title.to_owned()
        } else {
            format!("{title} · {}", rows.len())
        };
        lines.push(table.header(&label, sort));
        let cursor = if active {
            self.browse.cursor.min(rows.len().saturating_sub(1))
        } else {
            0
        };
        let start = cursor
            .saturating_sub(limit / 2)
            .min(rows.len().saturating_sub(limit));
        for (i, row) in rows.iter().enumerate().skip(start).take(limit) {
            let branch = (self.browse.tree && matches!(row.item, Item::Vm(_) | Item::Process(..)))
                .then(|| {
                    if rows
                        .get(i + 1)
                        .is_some_and(|next| next.host.name == row.host.name)
                    {
                        "├"
                    } else {
                        "└"
                    }
                });
            lines.push(table.line(*row, active && i == cursor, branch));
        }
        if rows.is_empty() && limit > 0 {
            let mut l = Line::default();
            l.add(
                DIM,
                if page == Page::Processes {
                    "   No process samples  ·  check guest agent and vm.process.read"
                } else if !self.browse.query.is_empty() {
                    "   No matches  ·  Esc clears the filter"
                } else {
                    "   No visible entries"
                },
            );
            lines.push(l);
        }
        rows.get(cursor).copied()
    }

    fn guide(&self) -> Vec<Line> {
        let mut lines = vec![];
        for (key, desc) in [
            ("KEYS", "Press any key to return"),
            ("1 – 6   Tab", "Switch view"),
            (
                "↑ ↓   j k",
                "Select a row   ·   PgUp / PgDn   ·   Home / End",
            ),
            ("Enter   →", "Node → VMs → guest processes"),
            ("Esc   ←", "Clear filter or go back"),
            ("/", "Filter names, hosts, projects or PIDs"),
            ("c   m   i   n", "Sort by CPU, memory, I/O or name"),
            ("t", "Group workloads by host"),
            ("Space   q", "Freeze display   ·   Quit"),
            (
                "METRICS",
                "Only fresh host samples contribute to fleet totals",
            ),
            ("CPU", "100% = one thread in VM and process tables"),
            (
                "MEMORY",
                "Host usage or VM charge   ·   ALLOC is configured RAM",
            ),
            ("RATES", "Bytes per second   ·   K, M, G use powers of 1024"),
            (
                "COVERAGE",
                "Reporting nodes / visible nodes   ·   — unavailable",
            ),
        ] {
            let mut l = Line::default();
            l.pad(2).field(16, CPU, key, false).add(TEXT, desc);
            lines.push(l);
        }
        lines
    }

    pub fn screen(&self, width: usize, height: usize) -> Vec<Line> {
        if width < 52 || height < 10 {
            let mut line = Line::default();
            line.add(CPU, " Roostop  ").add(TEXT, "Resize to 52 × 10");
            line.clip(width);
            return vec![line];
        }
        let b = &self.browse;
        let show_charts = b.page == Page::Overview && !self.help && height >= 15 && width >= 72;
        let mut lines = vec![self.heading(width), self.tabs(width, show_charts)];
        let selected = if self.help {
            lines.extend(self.guide());
            None
        } else {
            if show_charts {
                let chart_height = if height >= 36 {
                    4
                } else if height >= 23 {
                    2
                } else {
                    1
                };
                if height >= 28 {
                    lines.push(Line::default());
                }
                lines.extend(charts::render(
                    &self.history,
                    self.fleet.total_nodes(),
                    width,
                    chart_height,
                ));
            }
            if height >= 24 {
                lines.push(Line::default());
            }
            if let Some(why) = &self.fleet.problem {
                let mut l = Line::default();
                l.add(GOLD, format!("  !  {why}"));
                lines.push(l);
            }
            if b.tree {
                let mut l = Line::default();
                l.add(CPU, "  ├ ").add(
                    TEXT,
                    if self.processes() {
                        "Grouped by node and VM"
                    } else {
                        "Grouped by node"
                    },
                );
                lines.push(l);
            }
            if b.page == Page::Processes || b.host.is_some() {
                let mut l = Line::default();
                l.add(CPU, "  › ");
                if let Some(h) = &b.host {
                    l.bold(TEXT, h).add(DIM, "   /   ");
                }
                if let Some(id) = &b.guest
                    && let Some(vm) = self
                        .fleet
                        .hosts
                        .iter()
                        .flat_map(|h| &h.guests)
                        .find(|g| g.id == *id)
                {
                    l.bold(TEXT, &vm.name).add(DIM, "   /   ");
                }
                if self.processes() {
                    l.add(TEXT, self.process_note());
                } else {
                    l.add(TEXT, "Virtual machines");
                }
                lines.push(l);
            }
            let room = height.saturating_sub(lines.len() + 2);
            let mut activity = 0;
            if b.page == Page::Overview && room >= 7 {
                let count = (room / 3).min(self.fleet.hosts.len().max(1));
                self.table(&mut lines, Page::Nodes, width, count);
                if room >= 16 {
                    lines.push(Line::default());
                }
                if room >= 15 && self.fleet.hosts.iter().any(|h| !h.events.is_empty()) {
                    activity = (room / 6).min(4);
                }
            }
            let reserved = if activity > 0 { 2 + activity } else { 0 };
            let count = height.saturating_sub(lines.len() + 3 + reserved);
            let selected = self.table(&mut lines, b.page, width, count);
            if activity > 0 {
                lines.push(Line::default());
                self.table(&mut lines, Page::Activity, width, activity);
            }
            selected
        };
        lines.resize(height - 2, Line::default());
        let mut info = Line::default();
        if self.editing || !b.query.is_empty() {
            info.add(CPU, "  / ").bold(TEXT, &b.query);
            if self.editing {
                info.add(CPU, "▏");
            }
            info.add(DIM, "   Esc clears");
        } else if !self.help {
            if let Some(row) = selected {
                info.add(CPU, "  › ").add(TEXT, row.detail());
            } else if let Some(reason) = self.fleet.hosts.iter().find_map(|h| h.problem.as_ref()) {
                info.add(GOLD, format!("  {reason}"));
            }
        }
        lines.push(info);
        let mut keys = Line::default();
        for (key, action) in [
            ("↑↓", "Move"),
            ("↵", "Open"),
            ("/", "Find"),
            ("?", "Help"),
            ("q", "Quit"),
            ("Space", "Hold"),
            ("c m i n", "Sort"),
            ("t", "Group"),
            ("Esc", "Back"),
        ] {
            if keys.len + key.len() + action.len() + 3 <= width {
                keys.pad(2).bold(CPU, key).add(DIM, format!(" {action}"));
            }
        }
        lines.push(keys);
        for l in &mut lines {
            l.clip(width)
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_processes_keep_their_sort_and_cursor_within_the_filter() {
        let mut ui = Ui::new("lab".into(), Page::Processes, false);
        ui.update(Arc::new(crate::demo::frame(122)));
        ui.key(KeyCode::Char('t'));
        ui.key(KeyCode::Char('m'));
        ui.browse.query = "prod".into();
        ui.key(KeyCode::End);
        let rows = ui.rows(Page::Processes);
        assert_eq!(ui.browse.cursor, rows.len() - 1);
        let names: Vec<_> = rows.iter().map(Row::name).collect();
        assert_eq!(
            names,
            [
                "gunicorn",
                "journald",
                "postgres",
                "journald",
                "meilisearch",
                "journald"
            ]
        );
        ui.update(Arc::default());
        assert_eq!(ui.browse.cursor, 0);
    }
}
