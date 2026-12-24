use std::net::SocketAddrV4;

use berth_spec::{VmPhase, VmSpec};
use berth_types::{
    Generation, Incarnation, Labels, Name, NodeId, OperationId, Protocol, UnixMillis, VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Operation, Resource, payload::json_payload};

pub type Vm = Resource<VmSpec, VmStatus>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmStatus {
    pub phase: VmPhase,
    pub node: NodeSummary,
    pub observed_generation: Generation,
    pub incarnation: Option<Incarnation>,
    pub last_stop: Option<StopRecord>,
    pub agent: AgentStatus,
    pub forwards: Vec<ForwardStatus>,
    /// Fields whose new value applies at the next restart.
    pub pending_restart: Vec<String>,
    pub expires_at: Option<UnixMillis>,
    pub lock: Option<LockInfo>,
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeSummary {
    pub id: NodeId,
    pub name: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopRecord {
    pub reason: StopReason,
    pub detail: String,
    pub incarnation: Incarnation,
    pub at: UnixMillis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    /// The guest shut itself down.
    Guest,
    GuestPanic,
    Requested,
    /// Powered off after the graceful time ran out.
    Forced,
    OutOfMemory,
    LaunchFailed,
    Crashed,
    HostShutdown,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentStatus {
    pub connected: bool,
    pub ready: bool,
    pub version: Option<String>,
    pub addresses: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForwardStatus {
    pub nic: Name,
    pub name: Name,
    pub protocol: Protocol,
    #[schemars(with = "String")]
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LockInfo {
    pub operation: OperationId,
    pub since: UnixMillis,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Condition {
    pub kind: String,
    pub ok: bool,
    pub message: String,
    pub since: UnixMillis,
}

/// The client chooses the id, so a repeated request creates one VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateVm {
    pub id: VmId,
    pub name: Name,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: VmSpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmCreated {
    pub vm: Vm,
    pub operation: Operation,
}

/// A JSON merge patch (RFC 7396) on the spec.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PatchVm {
    pub labels: Option<Labels>,
    pub spec: Option<serde_json::Value>,
}

/// The clone gets a fresh identity and no grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloneVm {
    pub id: VmId,
    pub name: Name,
    /// The source's project when absent.
    #[serde(default)]
    pub project: Option<Name>,
    #[serde(default)]
    pub labels: Labels,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanRequest {
    #[serde(default = "Name::default_project")]
    pub project: Name,
    pub spec: VmSpec,
}

/// A disposable VM. The spec's class is always `sandbox`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunSandbox {
    pub id: VmId,
    /// Derived from the id when absent.
    #[serde(default)]
    pub name: Option<Name>,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    pub image: berth_spec::ImageRef,
    pub ttl_seconds: u64,
    #[serde(default)]
    pub spec: VmSpec,
}

json_payload!(
    CloneVm,
    CreateVm,
    PatchVm,
    PlanRequest,
    RunSandbox,
    VmCreated
);
