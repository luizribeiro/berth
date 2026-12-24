use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
};

use berth_api::{DesiredPower, LockInfo, Operation};
use berth_auth::{OwnerChain, Signed, Target, VmClassTag};
use berth_fleet_core::{Capacity, VmRecord, requirements};
use berth_node_core::{Demand, Holding, HostPort, PortDemand};
use berth_ops::{StepRecord, VmOp};
use berth_spec::{AbiPin, GuestIdentity, VmSpec};
use berth_store::Record;
use berth_types::{
    Blake3, Generation, Incarnation, Labels, Name, NodeId, UnixMillis, VmId, VolumeId,
};
use serde::{Deserialize, Serialize};

use crate::origin;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmRow {
    pub id: VmId,
    pub name: Name,
    pub project: Name,
    pub labels: Labels,
    pub spec: VmSpec,
    pub generation: Generation,
    pub desired_power: DesiredPower,
    pub created_at: UnixMillis,
    pub chain: OwnerChain,
    /// What other nodes and clients may see as proof that the VM is here.
    pub signed: Signed<VmRecord>,
    /// Who asked for the VM, and the digest of the request.
    pub asked_by: String,
    pub body: Blake3,
    pub identity: GuestIdentity,
    pub nvram: VolumeId,
    pub disks: BTreeMap<Name, VolumeId>,
    /// Where the forwards of the spec listen, in its order.
    pub forwards: Vec<SocketAddrV4>,
    /// Absent until the first launch file is made.
    pub abi: Option<AbiPin>,
    pub lock: Option<LockInfo>,
}

impl Record for VmRow {
    const KIND: &'static str = "vm";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.id.to_string()
    }
}

impl VmRow {
    pub fn holding(&self) -> Holding {
        let ports = self.spec.forwards().zip(&self.forwards);
        Holding {
            origin: origin(&self.asked_by, &self.body),
            capacity: capacity(&self.spec),
            ports: ports
                .map(|((_, _, forward), host)| HostPort {
                    protocol: forward.protocol,
                    address: *host.ip(),
                    port: host.port(),
                })
                .collect(),
        }
    }

    pub fn target(&self, node: NodeId, incarnation: Option<Incarnation>) -> Target {
        let mut target = Target::vm(self.id, node, self.project.clone(), self.chain.clone());
        target.class = Some(self.spec.class.into());
        target.incarnation = incarnation;
        target
    }
}

fn capacity(spec: &VmSpec) -> Capacity {
    requirements(spec, &BTreeMap::new()).capacity
}

pub fn demand(spec: &VmSpec) -> Demand {
    let ports = spec.forwards().map(|(_, _, forward)| PortDemand {
        protocol: forward.protocol,
        address: forward.host_address,
        port: forward.host_port,
    });
    Demand {
        capacity: capacity(spec),
        ports: ports.collect(),
    }
}

pub fn addresses(ports: &[HostPort]) -> Vec<SocketAddrV4> {
    let address = |port: &HostPort| -> (Ipv4Addr, u16) { (port.address, port.port) };
    ports
        .iter()
        .map(address)
        .map(|(ip, port)| SocketAddrV4::new(ip, port))
        .collect()
}

/// An operation with everything that is needed to continue it after a crash.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationRow {
    pub operation: Operation,
    pub op: VmOp,
    pub journal: Vec<StepRecord>,
    /// The VM may be gone before anybody asks how its deletion went.
    pub project: Name,
    pub chain: OwnerChain,
    pub sandbox: bool,
}

impl Record for OperationRow {
    const KIND: &'static str = "operation";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.operation.id.to_string()
    }
}

impl OperationRow {
    pub fn target(&self) -> Target {
        let (project, chain) = (self.project.clone(), self.chain.clone());
        let mut vm = Target::vm(self.op.vm(), self.operation.node, project, chain);
        vm.class = Some(if self.sandbox {
            VmClassTag::Sandbox
        } else {
            VmClassTag::Pet
        });
        Target::operation(self.operation.id, vm)
    }
}
