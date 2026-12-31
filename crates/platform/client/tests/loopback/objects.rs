//! Replies of the API with as little in them as possible.

use roost_api::{
    AgentStatus, DesiredPower, Kind, Metadata, NodeSummary, OpKind, OpState, Operation, PlanReply,
    ProblemCode, Resource, Vm, VmCreated, VmPath, VmStatus,
};
use roost_auth::{Creator, OwnerChain, Signed};
use roost_client::ClientError;
use roost_fleet_core::{Decision, RejectedNode, ScoredNode, VmRecord};
use roost_spec::{VmPhase, VmSpec};
use roost_types::{
    Blake3, Epoch, FleetId, Generation, Labels, Name, NodeId, ObjectId, OperationId, Origins,
    ReservationId, UniqueName, UnixMillis, VmId, VmRef,
};

use crate::fleet::{FLEET, name, node, node_key};

pub fn code(error: &ClientError) -> Option<ProblemCode> {
    error.problem().map(|problem| problem.code)
}

pub fn by_name(vm: &str) -> VmPath {
    VmPath {
        vm: VmRef::Name(name(vm)),
    }
}

pub fn by_id(n: u8) -> VmPath {
    VmPath {
        vm: VmRef::Id(vm_id(n)),
    }
}

pub fn vm_id(n: u8) -> VmId {
    VmId::new(UnixMillis(1_700_000_000_000), [n; 10])
}

pub fn vm(id: VmId, vm_name: &Name, host: NodeId) -> Vm {
    Resource {
        kind: Kind::Vm,
        metadata: Metadata {
            id: id.to_string(),
            name: vm_name.clone(),
            project: Some(Name::default_project()),
            project_id: None,
            labels: Labels::default(),
            generation: Generation(1),
            resource_version: "v1".into(),
            managed_by: None,
            created_at: UnixMillis(0),
            owner: None,
            partial: false,
        },
        spec: VmSpec::default(),
        status: VmStatus {
            phase: VmPhase::Pending,
            desired_power: DesiredPower::Running,
            node: NodeSummary {
                id: host,
                name: name("host"),
            },
            observed_generation: Generation(1),
            incarnation: None,
            last_stop: None,
            agent: AgentStatus::default(),
            disks: Vec::new(),
            nics: Vec::new(),
            forwards: Vec::new(),
            pending_restart: Vec::new(),
            expires_at: None,
            restart_at: None,
            idle: None,
            delete_at: None,
            kept_longer: None,
            lock: None,
            conditions: Vec::new(),
            missing: Vec::new(),
            cpu: None,
            user_data_digest: None,
            abi: None,
            origins: Origins::default(),
        },
    }
}

pub fn operation(n: u8, vm: VmId, host: NodeId, state: OpState) -> Operation {
    Operation {
        backup: None,
        id: OperationId::new(UnixMillis(0), [n; 10]),
        node: host,
        vm: Some(vm),
        kind: OpKind::Create,
        state,
        error: None,
        steps: Vec::new(),
        created_at: UnixMillis(0),
        finished_at: None,
    }
}

pub fn created(id: VmId, host: NodeId) -> VmCreated {
    VmCreated {
        vm: vm(id, &name("web"), host),
        operation: operation(1, id, host, OpState::Running),
    }
}

pub fn plan(nodes: impl IntoIterator<Item = u8>) -> PlanReply {
    let chosen = nodes.into_iter().map(|n| ScoredNode {
        backend: None,
        node: node(n),
        name: name("candidate"),
        total: 1,
        headroom: 1,
        cached: 1,
        near: 1,
        history: 1,
        wishes: 1,
    });
    PlanReply {
        decision: Decision {
            chosen: chosen.collect(),
            rejected: vec![RejectedNode {
                node: node(250),
                name: name("full"),
                reasons: vec!["needs 2 GiB more".into()],
                unsupported: Vec::new(),
                excluded: false,
            }],
        },
        pins: [(name("debian"), roost_types::Sha256::of(b"debian"))].into(),
        lifetime: None,
    }
}

/// A claim to hold the VM `web`, signed by node `signer`.
pub fn record(vm: VmId, holder: NodeId, signer: u8) -> Signed<VmRecord> {
    record_in(FLEET, vm, holder, signer)
}

pub fn record_in(fleet: FleetId, vm: VmId, holder: NodeId, signer: u8) -> Signed<VmRecord> {
    let creator = Creator::LocalAdmin {
        node: holder,
        uid: 0,
    };
    let record = VmRecord {
        fleet,
        vm,
        node: holder,
        epoch: Epoch(1),
        name: name("web"),
        project: UniqueName {
            name: Name::default_project(),
            id: ObjectId::new([5; 16]),
        },
        spec_hash: Blake3::of(b""),
        chain: OwnerChain::new(creator, vm, holder),
        reservation: ReservationId::new(UnixMillis(0), [0; 10]),
        at: UnixMillis(0),
        hand_overs: Vec::new(),
    };
    Signed::sign(&record, &node_key(signer)).unwrap()
}
