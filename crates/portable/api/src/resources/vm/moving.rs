use roost_types::{NodeId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::SwitchBackend;
use crate::{
    NoBody, NoPath, NoQuery, NodeRef, ProjectQuery, Upgrade, VmPath, declare::ops,
    payload::json_payload, rule::touches,
};

ops! {
    target: Vm, runs_on: Host, guests: Never;

    /// Move a stopped VM to another node
    VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
        (VmPath, ProjectQuery, MoveVm) -> MoveReply
        {
            requires: VmConfigure,
            uses: [
                OnTarget(VmPower),
                Each(MoveObject::NewVm, VmCreate),
                Each(MoveObject::Destination, NodeTarget),
                Each(MoveObject::Switched, VmCredentials),
                Each(MoveObject::Pool, StorageUse),
                Each(MoveObject::Network, NetworkUse),
                Each(MoveObject::OpenNetwork, NetworkExpose),
                Each(MoveObject::Nested, VmNest),
            ],
            listed_first: [VmCredentials],
            not_in_manifest: "An operation is not a state.",
        }

    /// Transfer a stopped VM between nodes
    NODERPC_MOVE: "noderpc.move" Get "/v1/node/move"
        (NoPath, NoQuery, NoBody) -> Upgrade
        { requires: NodeRpc, target: Node, runs_on: Local, caller: Node, success: 101 }
}

touches! {
    /// Cancelling a move touches none of these. It gives the destination nothing, and has to work after
    /// that node has left the fleet.
    MoveObject {
        /// the VM that the destination gets, in the same project, unless the move is cancelled
        NewVm,
        /// the destination, unless the move is cancelled
        Destination,
        /// the VM, when it switches its backend
        Switched,
        /// each storage pool of the destination that gets a disk
        Pool,
        /// the network of the project on the destination, when the VM has an interface
        Network,
        /// the network of the project on the destination, when the guest reaches services of the host or
        /// a port is open on more than the loopback address
        OpenNetwork,
        /// the VM that the destination gets, when it may run VMs of its own
        Nested,
    }
}

/// A stopped VM stays stopped on its new node. Repeat the request to resume a move.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MoveVm {
    pub to: NodeRef,
    /// Request a fresh hardware pin at the destination. Omit to preserve firmware and the exact ABI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_backend: Option<SwitchBackend>,
    #[doc(alias = "vm.move.preflight")]
    #[serde(default)]
    pub dry_run: bool,
    #[doc(alias = "vm.move.cancel")]
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MoveReply {
    /// A dry run could not ask the destination, so its compatibility remains unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unavailable: bool,
    pub vm: VmId,
    pub from: NodeId,
    pub to: NodeId,
    pub complete: bool,
    pub blockers: Vec<String>,
}

json_payload!(MoveReply, MoveVm);
