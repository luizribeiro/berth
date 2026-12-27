use std::{collections::BTreeMap, time::Instant};

use berth_api::{ListQuery, NoBody, NoPath, Vm, ops};
use berth_client::{Client, ClientError};
use berth_transport::PathInfo;
use berth_types::{Incarnation, Name, NodeId, VmId};

use super::State;
use crate::model::{Activity, Guest, Host, Pool};

pub(super) struct Inventory {
    pub id: Option<NodeId>,
    pub row: Host,
    runs: BTreeMap<VmId, Incarnation>,
}

fn matches(filter: Option<&str>, name: &str, id: &str) -> bool {
    filter.is_none_or(|f| f == id || f == name)
}

fn guest(vm: Vm) -> Guest {
    Guest {
        name: vm.metadata.name.to_string(),
        id: vm.metadata.id,
        project: vm
            .metadata
            .project
            .map(|p| p.to_string())
            .unwrap_or_default(),
        phase: vm.status.phase.to_string(),
        backend: vm.status.abi.map(|abi| abi.backend).unwrap_or_default(),
        agent: vm.status.agent.state.to_string(),
        allocated: vm.spec.memory.mib.and_then(|m| m.checked_bytes()),
        vcpus: vm.spec.cpu.vcpus,
        ..Guest::default()
    }
}

pub(super) async fn fetch(
    client: &Client,
    project: Option<Name>,
    filter: Option<&str>,
) -> Result<Inventory, ClientError> {
    let all = ListQuery {
        local: true,
        project: None,
    };
    let query = ListQuery {
        local: true,
        project,
    };
    let (nodes, vms, storage, operations) = tokio::join!(
        client.call(&ops::NODE_LIST, NoPath {}, all.clone(), NoBody),
        client.call(&ops::VM_LIST, NoPath {}, query.clone(), NoBody),
        client.call(&ops::STORAGE_LIST, NoPath {}, all, NoBody),
        client.call(&ops::OPERATION_LIST, NoPath {}, query, NoBody),
    );
    let mut row = Host::default();
    let mut id = client.options().node;
    let mut runs = BTreeMap::new();
    let mut errors = Vec::new();
    match nodes {
        Ok(nodes) => {
            if let Some(node) = nodes.items.into_iter().next() {
                let s = node.status;
                id = Some(s.id);
                row.name = node.metadata.name.to_string();
                row.platform = format!("{} {}", s.host_os.as_deref().unwrap_or(""), s.arch)
                    .trim()
                    .to_owned();
                row.threads = s.machine.map(|m| m.cpu_threads);
                row.problem = s.problem.or(s.relay_problem);
            }
        }
        Err(error) if vms.is_err() => return Err(error),
        Err(error) => errors.push(format!("nodes: {error}")),
    }
    match vms {
        Ok(vms) => {
            for vm in vms.items {
                if !matches(filter, vm.metadata.name.as_str(), &vm.metadata.id) {
                    continue;
                }
                if row.name.is_empty() {
                    row.name = vm.status.node.name.to_string();
                }
                if *id.get_or_insert(vm.status.node.id) != vm.status.node.id {
                    return Err(ClientError::Reply("VM belongs to another node".into()));
                }
                if let Some(incarnation) = vm.status.incarnation {
                    runs.insert(
                        vm.metadata
                            .id
                            .parse()
                            .map_err(|_| ClientError::Reply("invalid VM id".into()))?,
                        incarnation,
                    );
                }
                row.guests.push(guest(vm));
            }
        }
        Err(error) => errors.push(format!("VMs: {error}")),
    }
    match storage {
        Ok(items) => {
            for pool in items.items {
                if *id.get_or_insert(pool.status.node) == pool.status.node {
                    row.pools.push(Pool {
                        name: pool.metadata.name.to_string(),
                        total: pool.status.total,
                        used: pool.status.used,
                        free: pool.status.free,
                        problem: pool.status.problem,
                    });
                }
            }
        }
        Err(error) => errors.push(format!("storage: {error}")),
    }
    match operations {
        Ok(items) => {
            for op in items.items {
                if *id.get_or_insert(op.node) != op.node {
                    continue;
                }
                let target = op.vm.map(|vm| vm.to_string());
                let named = row.guests.iter().find(|vm| Some(&vm.id) == target.as_ref());
                if filter.is_some() && named.is_none() && filter != target.as_deref() {
                    continue;
                }
                row.events.push(Activity {
                    at: op.finished_at.unwrap_or(op.created_at).0,
                    action: op.kind.to_string(),
                    state: op.state.to_string(),
                    target: named
                        .map(|vm| vm.name.clone())
                        .or(target)
                        .unwrap_or_default(),
                });
            }
        }
        Err(error) => errors.push(format!("activity: {error}")),
    }
    if row.name.is_empty() && (!row.events.is_empty() || !row.pools.is_empty()) {
        row.name = id.map(|n| n.to_string()).unwrap_or_default();
    }
    if id.is_some() && client.options().node.is_some() && id != client.options().node {
        return Err(ClientError::Reply(
            "inventory belongs to another node".into(),
        ));
    }
    row.status = "online".into();
    row.seen = Some(Instant::now());
    row.path = match id.and_then(|n| client.path(&n)) {
        Some(PathInfo::Direct) => "direct",
        Some(PathInfo::Relay { .. }) => "relay",
        _ if client.context().is_none() => "local",
        _ => "",
    }
    .into();
    if !errors.is_empty() {
        row.problem = Some(errors.join(", "));
    }
    Ok(Inventory { id, row, runs })
}

impl State {
    pub(super) fn refresh(&mut self, mut inventory: Inventory) {
        if self.id != inventory.id {
            *self = Self::default();
        }
        let mut guests: BTreeMap<_, _> = self
            .row
            .guests
            .drain(..)
            .filter_map(|vm| Some((vm.id.parse::<VmId>().ok()?, vm)))
            .collect();
        // Neither the VM name nor the host PID identifies a particular run of a VM.
        let same_run = |id: &VmId| {
            inventory
                .runs
                .get(id)
                .is_some_and(|run| self.runs.get(id) == Some(run))
        };
        self.snapshots.retain(|id, _| same_run(id));
        if let Some(sample) = &mut self.previous {
            sample.vms.retain(|id, _| same_run(id));
        }
        for vm in &mut inventory.row.guests {
            if let Ok(id) = vm.id.parse()
                && same_run(&id)
                && let Some(old) = guests.remove(&id)
            {
                vm.usage = old.usage;
                if vm.phase == "running" && vm.agent == "ready" {
                    vm.processes = old.processes;
                    vm.process_error = old.process_error;
                    vm.truncated = old.truncated;
                } else {
                    self.snapshots.remove(&id);
                }
            }
        }
        inventory.row.usage = std::mem::take(&mut self.row.usage);
        inventory.row.total = self.row.total;
        self.runs = inventory.runs;
        self.id = inventory.id;
        self.row = inventory.row;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use berth_types::UnixMillis;

    #[test]
    fn refresh_drops_revoked_and_restarted_guest_data() {
        let id = VmId::new(UnixMillis(1), [0; 10]);
        let snapshot = |n| Inventory {
            id: Some(NodeId::new([0; 16])),
            row: Host {
                guests: vec![Guest {
                    id: id.to_string(),
                    ..Guest::default()
                }],
                ..Host::default()
            },
            runs: BTreeMap::from([(id, Incarnation::new(UnixMillis(n), [0; 10]))]),
        };
        let mut state = State::default();
        state.refresh(snapshot(1));
        state.row.guests.push(Guest::default());
        state.row.guests[0].usage.cpu = Some(12.);
        state.refresh(snapshot(1));
        assert_eq!(state.row.guests.len(), 1);
        assert_eq!(state.row.guests[0].usage.cpu, Some(12.));
        state.refresh(snapshot(2));
        assert_eq!(state.row.guests[0].usage.cpu, None);
    }
}
