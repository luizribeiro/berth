use berth_api::{
    AgentStatus, DesiredPower, ForwardStatus, Kind, Metadata, NodeSummary, OpKind, OwnerInfo,
    Problem, StopReason, StopRecord, Vm, VmStatus,
};
use berth_privd_proto::{ActiveState, CoreRequest, ExitRecord, HostReply, UnitState};
use berth_spec::VmPhase;
use berth_store::Versioned;

use crate::{
    Node,
    platform::{ask, unexpected},
    records::VmRow,
};

impl Node {
    pub async fn view(&self, stored: Versioned<VmRow>, units: &[UnitState]) -> Result<Vm, Problem> {
        let row = stored.record;
        let unit = units.iter().find(|unit| unit.vm == row.id);
        let is_up = unit.is_some_and(|unit| !unit.vmm.is_down());
        let last_stop = if is_up {
            None
        } else {
            let exit = ask(&self.deps, CoreRequest::ExitRecord { vm: row.id }).await?;
            let HostReply::Exit(exit) = exit else {
                return Err(unexpected());
            };
            exit.map(|exit| stop_record(&exit, row.desired_power))
        };
        let nodes = self.deps.late.fleet()?.node_facts();
        let node = nodes.get(&self.deps.node.id);
        let forwards = row.spec.forwards().zip(&row.forwards);
        let status = VmStatus {
            phase: phase(&row, unit),
            desired_power: row.desired_power,
            node: NodeSummary {
                id: self.deps.node.id,
                name: node.map_or_else(|| self.deps.node.name.clone(), |node| node.name.clone()),
            },
            observed_generation: unit.map_or(row.generation, |unit| unit.generation),
            incarnation: unit.filter(|_| is_up).and_then(|unit| unit.incarnation),
            last_stop,
            agent: AgentStatus::default(),
            forwards: forwards
                .map(|((nic, name, forward), host)| ForwardStatus {
                    nic: nic.clone(),
                    name: name.clone(),
                    protocol: forward.protocol,
                    host: *host,
                    guest_port: forward.guest_port,
                })
                .collect(),
            pending_restart: Vec::new(),
            expires_at: None,
            lock: row.lock,
            conditions: Vec::new(),
            user_data_digest: None,
            abi: row.abi,
        };
        Ok(Vm {
            kind: Kind::Vm,
            metadata: Metadata {
                id: row.id.to_string(),
                name: row.name,
                project: Some(row.project),
                labels: row.labels,
                generation: row.generation,
                resource_version: stored.version.0.to_string(),
                managed_by: None,
                created_at: row.created_at,
                owner: OwnerInfo::of(&row.chain),
            },
            spec: row.spec,
            status,
        })
    }
}

fn phase(row: &VmRow, unit: Option<&UnitState>) -> VmPhase {
    match unit.map_or(ActiveState::Inactive, |unit| unit.vmm) {
        ActiveState::Activating => VmPhase::Starting,
        ActiveState::Active => VmPhase::Running,
        ActiveState::Deactivating => VmPhase::Stopping,
        ActiveState::Failed => VmPhase::Failed,
        ActiveState::Inactive => {
            let creates = |reason: &str| reason == OpKind::Create.key();
            if row.lock.as_ref().is_some_and(|lock| creates(&lock.reason)) {
                VmPhase::Pending
            } else {
                VmPhase::Stopped
            }
        }
    }
}

fn stop_record(exit: &ExitRecord, desired: DesiredPower) -> StopRecord {
    let requested = desired == DesiredPower::Stopped;
    let reason = match (exit.oom, exit.code) {
        (true, _) => StopReason::OutOfMemory,
        (_, Some(0)) if requested => StopReason::Requested,
        (_, Some(0)) => StopReason::Guest,
        (_, None) if requested => StopReason::Forced,
        _ => StopReason::Crashed,
    };
    let detail = match (exit.code, exit.signal) {
        (Some(code), _) => format!("the VMM exited with status {code}"),
        (_, Some(signal)) => format!("signal {signal} ended the VMM"),
        _ => String::new(),
    };
    StopRecord {
        reason,
        detail,
        incarnation: exit.incarnation,
        at: exit.at,
    }
}
