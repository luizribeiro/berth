mod inventory;
mod rates;

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use berth_api::{NoBody, NoPath, ProjectQuery, Telemetry, VmPath, VmProcesses, ops};
use berth_auth::NodeRef;
use berth_client::{Client, ClientError};
use berth_types::{Incarnation, Name, NodeId, VmId, VmRef};
use futures_util::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::{
    sync::{Semaphore, watch},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

use crate::model::{Fleet, Host, Inspection, Usage};

#[derive(Clone)]
struct Options {
    project: Option<Name>,
    node: Option<String>,
    vm: Option<String>,
    permits: Arc<Semaphore>,
    processes: watch::Receiver<Inspection>,
}

type Member = Option<NodeId>;
type Report = Result<Option<Host>, String>;
type Reports = BTreeMap<Member, watch::Receiver<Option<Report>>>;

async fn members(
    client: &Client,
    node: Option<&str>,
    wait: Duration,
) -> Result<Vec<Member>, ClientError> {
    time::sleep(wait).await;
    let Some(context) = client.context() else {
        return Ok(vec![None]);
    };
    let roster = match time::timeout(Duration::from_secs(4), client.roster()).await {
        Ok(Err(error))
            if error
                .problem()
                .is_some_and(|p| p.code == berth_api::ProblemCode::Forbidden) =>
        {
            // Project operators can have vm.read without fleet.read. The saved addresses
            // are sufficient to ask the nodes what this caller is still allowed to see.
            let target = node.and_then(|n| n.parse::<NodeId>().ok());
            return Ok(context
                .nodes
                .iter()
                .filter(|address| target.is_none_or(|id| id == address.node))
                .map(|address| Some(address.node))
                .collect());
        }
        Ok(result) => result?,
        Err(_) => return Err(ClientError::Timeout),
    };
    Ok(roster
        .nodes()
        .filter(|n| node.is_none_or(|f| f == n.name.as_str() || f == n.id.to_string()))
        .map(|n| Some(n.id))
        .collect())
}

fn expired(host: &Host) -> bool {
    host.seen.is_none_or(|t| t.elapsed().as_secs() >= 6)
}

fn fleet(reports: &mut Reports, problem: Option<&str>, single_node: bool) -> Fleet {
    let mut hosts = Vec::new();
    let mut errors = Vec::new();
    for report in reports.values_mut() {
        match &*report.borrow_and_update() {
            Some(Ok(Some(host))) => {
                let mut row = host.clone();
                if row.status == "online" && expired(&row) {
                    row.status = "stale".into();
                    for vm in &mut row.guests {
                        vm.processes = None;
                    }
                }
                hosts.push(row);
            }
            Some(Err(reason)) => errors.push(reason.clone()),
            None => errors.push("awaiting inventory".into()),
            _ => {}
        }
    }
    if single_node {
        // Without a roster, several addresses may need to answer to resolve one name.
        errors.truncate(usize::from(hosts.is_empty()));
    }
    hosts.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let problem = problem.map(str::to_owned).or_else(|| {
        if !errors.is_empty() {
            Some(format!(
                "{} missing inventory · {}",
                errors.len(),
                errors[0]
            ))
        } else if hosts.is_empty() {
            Some("No matching nodes or workloads visible".into())
        } else {
            None
        }
    });
    Fleet {
        hosts,
        missing: errors.len(),
        problem,
    }
}

pub async fn run(
    client: Client,
    project: Option<Name>,
    node: Option<String>,
    vm: Option<String>,
    processes: watch::Receiver<Inspection>,
    output: watch::Sender<Arc<Fleet>>,
) {
    let options = Options {
        project,
        node,
        vm,
        processes,
        permits: Arc::new(Semaphore::new(12)),
    };
    let client = client.within(Duration::from_secs(3));
    let mut reports = Reports::new();
    let mut workers = JoinSet::new();
    let mut discover = Box::pin(members(&client, options.node.as_deref(), Duration::ZERO));
    let mut problem = None;
    let mut publish = time::interval(Duration::from_secs(1));
    publish.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = output.closed() => return,
            result = &mut discover => {
                let wait = if result.is_ok() { 15 } else { 3 };
                discover = Box::pin(members(&client, options.node.as_deref(), Duration::from_secs(wait)));
                match result {
                    Ok(members) => {
                        problem = members.is_empty().then(|| "No matching node".into());
                        reports.retain(|id, _| members.contains(id));
                        for id in members {
                            if reports.contains_key(&id) { continue; }
                            let at = match id {
                                Some(id) => client.at(&NodeRef::Id(id)).await,
                                None => Ok(client.clone()),
                            };
                            match at {
                                Ok(at) => {
                                    let (tx, rx) = watch::channel(None);
                                    reports.insert(id, rx);
                                    workers.spawn(poll(at, options.clone(), tx));
                                }
                                Err(error) => problem = Some(error.to_string()),
                            }
                        }
                    }
                    Err(error) => {
                        if error.is_denied() {
                            reports.clear();
                        }
                        problem = Some(error.to_string());
                    }
                }
            }
            result = workers.join_next(), if !workers.is_empty() => {
                if let Some(Err(error)) = result {
                    reports.retain(|_, report| report.has_changed().is_ok());
                    problem = Some(format!("Node polling stopped: {error}"));
                }
            },
            _ = publish.tick() => {
                if !reports.is_empty() || problem.is_some() {
                    output.send_replace(Arc::new(fleet(&mut reports, problem.as_deref(), options.node.is_some())));
                }
            }
        }
    }
}

#[derive(Default)]
struct State {
    id: Member,
    row: Host,
    previous: Option<Telemetry>,
    runs: BTreeMap<VmId, Incarnation>,
    snapshots: BTreeMap<VmId, (Instant, VmProcesses)>,
}

type Response = (VmId, Result<VmProcesses, ClientError>);

impl State {
    fn targets(&self, inspection: &Inspection) -> Vec<VmId> {
        self.row
            .guests
            .iter()
            .filter(|vm| {
                inspection.includes(&self.row.name, &vm.id)
                    && vm.phase == "running"
                    && vm.agent == "ready"
            })
            .filter_map(|vm| vm.id.parse().ok())
            .collect()
    }

    fn requests(&self, client: &Client, options: &Options) -> BoxStream<'static, Response> {
        let ids = self.targets(&options.processes.borrow());
        let client = client.clone();
        let permits = options.permits.clone();
        let project = options.project.clone();
        stream::iter(ids)
            .map(move |id| {
                let client = client.clone();
                let permits = permits.clone();
                let query = ProjectQuery {
                    project: project.clone(),
                };
                async move {
                    let _permit = permits.acquire().await;
                    let path = VmPath { vm: VmRef::Id(id) };
                    (
                        id,
                        client.call(&ops::VM_PROCESSES, path, query, NoBody).await,
                    )
                }
            })
            .buffer_unordered(4)
            .boxed()
    }

    fn clear_processes(&mut self) {
        self.snapshots.clear();
        for vm in &mut self.row.guests {
            vm.processes = None;
            vm.process_error = None;
            vm.truncated = false;
        }
    }

    fn reply(&mut self, (id, result): Response) {
        let key = id.to_string();
        let Some(vm) = self.row.guests.iter_mut().find(|vm| vm.id == key) else {
            return;
        };
        let old = self.snapshots.remove(&id).map(|(_, data)| data);
        vm.truncated = false;
        vm.processes = None;
        vm.process_error = None;
        match result {
            Ok(snapshot)
                if self.runs.get(&id) == Some(&snapshot.incarnation)
                    && vm.phase == "running"
                    && vm.agent == "ready" =>
            {
                if old.as_ref().is_some_and(|o| o.boot_id != snapshot.boot_id) {
                    vm.usage = Usage::default();
                    if let Some(previous) = &mut self.previous {
                        previous.vms.remove(&id);
                    }
                }
                vm.truncated = snapshot.truncated;
                vm.processes = Some(rates::processes(old.as_ref(), &snapshot));
                self.snapshots.insert(id, (Instant::now(), snapshot));
            }
            Err(error) => vm.process_error = Some(error.to_string()),
            _ => {}
        }
    }

    fn expire_processes(&mut self) {
        self.snapshots
            .retain(|_, (at, _)| at.elapsed().as_secs() < 6);
        for vm in &mut self.row.guests {
            if vm.processes.is_some()
                && !vm
                    .id
                    .parse()
                    .is_ok_and(|id: VmId| self.snapshots.contains_key(&id))
            {
                vm.processes = None;
                vm.truncated = false;
                vm.process_error = Some("Stale process sample".into());
            }
        }
    }

    fn update(&mut self, data: Result<Telemetry, ClientError>) -> bool {
        let mut changed = false;
        match data {
            Ok(sample) if self.id == Some(sample.node) => {
                self.row.seen = Some(Instant::now());
                self.row.status = "online".into();
                if self.row.problem.as_deref() == Some("Telemetry unavailable") {
                    self.row.problem = None;
                }
                if sample.host.is_none() {
                    self.row.threads = None;
                    self.row.platform.clear();
                }
                if let Some(before) = &self.previous {
                    changed = before.runs != sample.runs;
                    let visible =
                        |id: &VmId| !before.vms.contains_key(id) || sample.vms.contains_key(id);
                    self.row
                        .guests
                        .retain(|vm| vm.id.parse::<VmId>().is_ok_and(|id| visible(&id)));
                    self.snapshots
                        .retain(|id, _| visible(id) && before.runs.get(id) == sample.runs.get(id));
                    if changed {
                        self.runs.retain(|id, run| sample.runs.get(id) == Some(run));
                    }
                }
                if self.previous.as_ref() != Some(&sample) {
                    rates::apply(&mut self.row, self.previous.as_ref(), &sample);
                    self.previous = Some(sample);
                }
            }
            _ => {
                self.previous = None;
                self.row.usage = Usage::default();
                self.row.total = None;
                for vm in &mut self.row.guests {
                    vm.usage = Usage::default();
                }
                self.row
                    .problem
                    .get_or_insert_with(|| "Telemetry unavailable".into());
            }
        }
        changed
    }

    async fn refresh_node(
        &mut self,
        client: &Client,
        options: &Options,
        next_inventory: &mut Instant,
    ) -> Result<bool, ClientError> {
        let query = ProjectQuery {
            project: options.project.clone(),
        };
        let inventory = async {
            if Instant::now() < *next_inventory {
                return None;
            }
            Some(inventory::fetch(client, options.project.clone(), options.vm.as_deref()).await)
        };
        let (inventory, sample) = tokio::join!(
            inventory,
            client.call(&ops::TELEMETRY_LIST, NoPath {}, query, NoBody)
        );
        if let Some(result) = inventory {
            match result {
                Ok(info) => {
                    self.refresh(info);
                    *next_inventory = Instant::now() + Duration::from_secs(4);
                }
                Err(error) if error.is_denied() || self.row.name.is_empty() => return Err(error),
                Err(error) => self.row.problem = Some(error.to_string()),
            }
        }
        if self.row.name.is_empty()
            || options.node.as_deref().is_some_and(|n| {
                n != self.row.name && !self.id.is_some_and(|id| id.to_string() == n)
            })
        {
            return Ok(false);
        }
        match sample {
            Err(error) if error.is_denied() => return Err(error),
            other => {
                if self.update(other) {
                    *next_inventory = Instant::now();
                }
            }
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|sample| sample.host.is_none())
            && self.row.guests.is_empty()
            && self.row.pools.is_empty()
            && self.row.events.is_empty()
        {
            return Ok(false);
        }
        self.expire_processes();
        if expired(&self.row) {
            self.row.status = "offline".into();
            self.clear_processes();
        }
        Ok(true)
    }
}

async fn poll(client: Client, mut options: Options, output: watch::Sender<Option<Report>>) {
    let mut state = State::default();
    let mut pending: Option<BoxStream<'static, Response>> = None;
    let mut refresh = time::interval(Duration::from_secs(1));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut next_inventory = Instant::now();
    loop {
        tokio::select! {
            _ = output.closed() => return,
            changed = options.processes.changed() => {
                if changed.is_err() { return; }
                pending = None;
                state.clear_processes();
            }
            response = async { pending.as_mut()?.next().await }, if pending.is_some() => {
                if let Some(response) = response {
                    state.reply(response);
                } else {
                    pending = None;
                }
                continue;
            }
            _ = refresh.tick() => {
                let result = state.refresh_node(&client, &options, &mut next_inventory).await;
                if !matches!(result, Ok(true)) {
                    if result.is_err() {
                        next_inventory = Instant::now();
                    }
                    state = State::default();
                    pending = None;
                    output.send_replace(Some(result.map(|_| None).map_err(|e| e.to_string())));
                    continue;
                }
            }
        }
        if *options.processes.borrow() != Inspection::Off && state.row.status == "online" {
            pending.get_or_insert_with(|| state.requests(&client, &options));
        } else {
            pending = None;
        }
        if !state.row.name.is_empty() {
            output.send_replace(Some(Ok(Some(state.row.clone()))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Guest, Process};
    use berth_api::{HostUsage, VmUsage};
    use berth_types::{Millis, UnixMillis};

    #[test]
    fn focused_inspection_asks_only_the_selected_guest() {
        let mut state = State::default();
        state.row.name = "attic".into();
        let id = |i| VmId::new(UnixMillis(i), [0; 10]);
        for i in 1..=3 {
            state.row.guests.push(Guest {
                id: id(i).to_string(),
                agent: "ready".into(),
                phase: "running".into(),
                ..Guest::default()
            });
        }
        let selected = Inspection::Guest {
            host: "attic".into(),
            id: id(2).to_string(),
        };
        assert_eq!(state.targets(&selected), [id(2)]);
        assert_eq!(state.targets(&Inspection::Fleet).len(), 3);
        assert!(state.targets(&Inspection::Off).is_empty());
        state.row.name = "studio".into();
        assert!(state.targets(&selected).is_empty());
    }

    #[test]
    fn missing_inventory_is_visible_without_naming_hidden_nodes() {
        let (_, visible) = watch::channel(Some(Ok(Some(Host {
            name: "attic".into(),
            ..Host::default()
        }))));
        let (_, hidden) = watch::channel(Some(Ok(None)));
        let mut reports = Reports::from([(None, visible), (Some(NodeId::new([1; 16])), hidden)]);
        let result = fleet(&mut reports, None, false);
        assert!(result.problem.is_none());
        assert_eq!(result.hosts.len(), 1);
        assert_eq!(result.total_nodes(), 1);
        let (_, waiting) = watch::channel(None);
        reports.insert(Some(NodeId::new([2; 16])), waiting);
        let result = fleet(&mut reports, None, false);
        assert_eq!(result.total_nodes(), 2);
        assert!(result.problem.unwrap().contains("1 missing inventory"));
        let (_, failed) = watch::channel(Some(Err("timeout".into())));
        reports.insert(Some(NodeId::new([2; 16])), failed);
        let result = fleet(&mut reports, None, false);
        assert_eq!(result.total_nodes(), 2);
        assert_eq!(result.hosts.len(), 1);
        let focused = fleet(&mut reports, None, true);
        assert_eq!(focused.total_nodes(), 1);
        assert!(focused.problem.is_none());
        reports.remove(&None);
        let (_, waiting) = watch::channel(None);
        reports.insert(Some(NodeId::new([3; 16])), waiting);
        assert_eq!(fleet(&mut reports, None, true).total_nodes(), 1);
    }

    #[test]
    fn a_reboot_in_the_same_vm_run_discards_guest_history() {
        let id = VmId::new(UnixMillis(0), [0; 10]);
        let incarnation = Incarnation::new(UnixMillis(1), [0; 10]);
        let mut state = State::default();
        state.runs.insert(id, incarnation);
        state.row.guests.push(Guest {
            id: id.to_string(),
            phase: "running".into(),
            agent: "ready".into(),
            usage: Usage {
                cpu: Some(10.),
                ..Usage::default()
            },
            ..Guest::default()
        });
        let mut sample = VmProcesses {
            boot_id: "a".into(),
            incarnation,
            uptime_ms: 1000,
            truncated: false,
            processes: vec![],
        };
        state.reply((id, Ok(sample.clone())));
        assert_eq!(state.row.guests[0].usage.cpu, Some(10.));
        sample.boot_id = "b".into();
        state.reply((id, Ok(sample)));
        assert_eq!(state.row.guests[0].usage.cpu, None);
        state.clear_processes();
        assert!(state.row.guests[0].processes.is_none());
        assert!(state.snapshots.is_empty());
    }

    #[test]
    fn disconnected_or_denied_guests_lose_process_details() {
        let id = VmId::new(UnixMillis(0), [0; 10]);
        let mut state = State::default();
        state.row.guests.push(Guest {
            id: id.to_string(),
            processes: Some(vec![Process::default()]),
            ..Guest::default()
        });
        state.reply((id, Err(ClientError::Timeout)));
        assert!(state.row.guests[0].processes.is_none());
        assert!(state.row.guests[0].process_error.is_some());
    }

    #[test]
    fn fast_restart_with_rising_counters_waits_for_a_second_sample() {
        let node = NodeId::new([7; 16]);
        let id = VmId::new(UnixMillis(0), [0; 10]);
        let mut state = State {
            id: Some(node),
            ..State::default()
        };
        state.row.guests.push(Guest {
            id: id.to_string(),
            ..Guest::default()
        });
        let sample = |run, time| {
            Ok(Telemetry {
                node,
                sampled_at: Millis(time),
                host: None,
                runs: BTreeMap::from([(id, Incarnation::new(UnixMillis(run), [0; 10]))]),
                vms: BTreeMap::from([(
                    id,
                    VmUsage {
                        cpu_usec: Some(500 * time),
                        read_bytes: Some(3 * time),
                        ..VmUsage::default()
                    },
                )]),
            })
        };
        for time in [500, 750] {
            let mut unknown = sample(1, time).unwrap();
            unknown.runs.clear();
            state.update(Ok(unknown));
        }
        assert!(state.row.guests[0].usage.cpu.is_none());
        state.update(sample(1, 1000));
        state.update(sample(1, 2000));
        assert_eq!(state.row.guests[0].usage.cpu, Some(50.));
        assert!(state.update(sample(2, 3000)));
        let usage = &state.row.guests[0].usage;
        assert_eq!(usage.cpu, None);
        assert_eq!(usage.read, None);
        assert_eq!(usage.history.len(), 1);
        state.update(sample(2, 4000));
        assert_eq!(state.row.guests[0].usage.read, Some(3000.));
    }

    #[test]
    fn old_nodes_keep_inventory_and_new_acl_results_remove_revoked_data() {
        let node = NodeId::new([1; 16]);
        let vm = VmId::new(UnixMillis(0), [0; 10]);
        let mut state = State {
            id: Some(node),
            ..State::default()
        };
        state.row.guests.push(Guest {
            id: vm.to_string(),
            ..Guest::default()
        });
        state.update(Err(ClientError::Timeout));
        assert_eq!(state.row.guests.len(), 1);
        assert!(state.row.usage.cpu.is_none());
        let mut sample = Telemetry {
            runs: BTreeMap::new(),
            node,
            sampled_at: Millis(42),
            host: Some(HostUsage {
                memory_used_bytes: Some(123),
                ..HostUsage::default()
            }),
            vms: BTreeMap::from([(vm, VmUsage::default())]),
        };
        state.update(Ok(sample.clone()));
        assert_eq!(state.row.usage.memory, Some(123));
        sample.host = None;
        sample.vms.clear();
        state.update(Ok(sample));
        assert_eq!(state.row.usage.memory, None);
        assert!(state.row.guests.is_empty());
    }
}
