use std::{collections::BTreeMap, net::SocketAddrV4};

use berth_fleet_core::Decision;
use berth_spec::{AbiPin, DiskSource, DiskSpec, ImageRef, RunStrategy, VmClass, VmPhase, VmSpec};
use berth_types::{
    Blake3, Generation, Incarnation, Labels, Name, NodeId, OperationId, Origins, Protocol, Sha256,
    UnixMillis, VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Metadata, Operation, Resource, payload::json_payload};

pub type Vm = Resource<VmSpec, VmStatus>;

impl Vm {
    /// For callers without `vm.credentials`: user data often holds passwords and keys. The status
    /// still has its digest.
    #[must_use]
    pub fn without_user_data(mut self) -> Self {
        if let Some(cloud_init) = &mut self.spec.cloud_init {
            cloud_init.user_data = None;
        }
        self
    }

    /// For whoever made the VM and may not read it: what the request said, or the spec of the
    /// original for a copy, and nothing about what others have changed since or how the VM is doing.
    #[must_use]
    pub fn as_asked(self, labels: Labels, spec: VmSpec) -> Self {
        let status = VmStatus {
            phase: VmPhase::Unknown,
            desired_power: DesiredPower::Unknown,
            node: self.status.node,
            observed_generation: Generation(0),
            incarnation: None,
            last_stop: None,
            agent: AgentStatus {
                state: AgentState::Unknown,
                ..AgentStatus::default()
            },
            forwards: Vec::new(),
            pending_restart: Vec::new(),
            expires_at: None,
            lock: None,
            conditions: Vec::new(),
            missing: Vec::new(),
            user_data_digest: None,
            origins: Origins::default(),
            abi: None,
        };
        let metadata = Metadata {
            labels,
            generation: Generation(1),
            resource_version: String::new(),
            ..self.metadata
        };
        let vm = Self {
            metadata,
            spec,
            status,
            ..self
        };
        vm.without_user_data()
    }
}

berth_types::keyed_enum!(
    /// What was last asked for. A property of the VM's state and not of its spec, so stopping a
    /// declared VM is not a drift from its declaration.
    DesiredPower {
        Running => "running",
        Stopped => "stopped",
        Unknown => "unknown",
    } else Unknown
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmStatus {
    pub phase: VmPhase,
    pub desired_power: DesiredPower,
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
    /// What VMs usually have, and this one does without. It is no fault, and the VM runs.
    pub missing: Vec<MissingCapability>,
    /// Changes with the user data. Nobody can check a guess with it, or compare two VMs, because each
    /// VM has a secret key for it.
    pub user_data_digest: Option<Blake3>,
    pub abi: Option<AbiPin>,
    /// Where the values of the spec came from that nobody chose for this VM, by their paths.
    #[serde(default, skip_serializing_if = "Origins::is_empty")]
    pub origins: Origins,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeSummary {
    pub id: NodeId,
    pub name: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StopRecord {
    pub reason: StopReason,
    pub detail: String,
    pub incarnation: Incarnation,
    pub at: UnixMillis,
}

berth_types::keyed_enum!(StopReason {
    /// The guest shut itself down.
    Guest => "guest",
    GuestPanic => "guestPanic",
    Requested => "requested",
    /// Powered off after the graceful time ran out.
    Forced => "forced",
    OutOfMemory => "outOfMemory",
    LaunchFailed => "launchFailed",
    Crashed => "crashed",
    HostShutdown => "hostShutdown",
    Unknown => "unknown",
} else Unknown);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub state: AgentState,
    pub version: Option<String>,
    /// What the guest says its addresses are.
    pub addresses: Vec<String>,
}

berth_types::keyed_enum!(
    #[derive(Default)]
    AgentState {
        /// Never seen since the VM started. Most images have no agent.
        #[default]
        Absent => "absent",
        Connected => "connected",
        /// Connected, and the guest reported that it is ready.
        Ready => "ready",
        /// Was connected and stopped answering.
        Lost => "lost",
        Unknown => "unknown",
    } else Unknown
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ForwardStatus {
    pub nic: Name,
    pub name: Name,
    pub protocol: Protocol,
    #[schemars(with = "String")]
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LockInfo {
    pub operation: OperationId,
    pub since: UnixMillis,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    pub kind: String,
    pub ok: bool,
    pub message: String,
    pub since: UnixMillis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MissingCapability {
    /// Such as `identity.vmgenid`. A newer node may know more of them than its client.
    pub capability: String,
    pub message: String,
}

/// A repeated request with the same id creates one VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateVm {
    /// Chosen by the client, or by the node it asks when absent. Guests may not choose one.
    #[serde(default)]
    pub id: Option<VmId>,
    pub name: Name,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    pub spec: VmSpec,
    /// The digest of each image that the spec names. The node that runs the VM refuses a name
    /// without one, so nobody can change what a signed request means.
    #[serde(default)]
    pub pins: BTreeMap<Name, Sha256>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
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
    #[serde(default)]
    pub id: Option<VmId>,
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

/// Where a VM would run, and what its images mean right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlanReply {
    pub decision: Decision,
    /// For [`CreateVm::pins`].
    pub pins: BTreeMap<Name, Sha256>,
}

/// A disposable VM. [`sandbox_to_create`] says what it stands for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunSandbox {
    #[serde(default)]
    pub id: Option<VmId>,
    pub name: Name,
    #[serde(default = "Name::default_project")]
    pub project: Name,
    #[serde(default)]
    pub labels: Labels,
    /// Becomes the disk `root`.
    pub image: ImageRef,
    pub ttl_seconds: u64,
    /// Everything else. `class`, `ttlSeconds` and the source of `root` are set from the above.
    #[serde(default)]
    pub spec: VmSpec,
    #[serde(default)]
    pub pins: BTreeMap<Name, Sha256>,
}

/// The VM that a sandbox request asks for. Depends on nothing else, so every node that checks the
/// signed request derives the same VM from it.
pub fn sandbox_to_create(request: &RunSandbox) -> CreateVm {
    let mut spec = request.spec.clone();
    spec.class = VmClass::Sandbox;
    spec.ttl_seconds = Some(request.ttl_seconds);
    // A sandbox that shuts itself down is done.
    if matches!(spec.run_strategy, None | Some(RunStrategy::Always)) {
        spec.run_strategy = Some(RunStrategy::RerunOnFailure);
    }
    let source = DiskSource::Image(request.image.clone());
    spec.disks
        .entry(Name::root_disk())
        .and_modify(|root| root.source = source.clone())
        .or_insert_with(|| DiskSpec::new(source));
    CreateVm {
        id: request.id,
        name: request.name.clone(),
        project: request.project.clone(),
        labels: request.labels.clone(),
        spec,
        pins: request.pins.clone(),
    }
}

json_payload!(
    CloneVm,
    CreateVm,
    PatchVm,
    PlanReply,
    PlanRequest,
    RunSandbox,
    VmCreated
);

#[cfg(test)]
mod tests {
    use berth_types::GiB;
    use serde_json::json;

    use super::*;

    fn sandbox(request: serde_json::Value) -> CreateVm {
        let request: RunSandbox = serde_json::from_value(request).unwrap();
        let create = sandbox_to_create(&request);
        assert_eq!(create, sandbox_to_create(&request));
        assert_eq!(berth_spec::validate(&create.spec), Ok(()));
        create
    }

    #[test]
    fn a_sandbox_is_a_vm_that_ends() {
        let create = sandbox(json!({
            "name": "job-1", "project": "lab", "image": "debian-13", "ttlSeconds": 60,
            "labels": { "job": "1" }, "spec": { "cpu": { "vcpus": 1 } },
        }));
        assert_eq!(create.id, None);
        assert_eq!(create.project.as_str(), "lab");
        assert_eq!(create.labels.0.len(), 1);
        assert_eq!(create.spec.class, VmClass::Sandbox);
        assert_eq!(create.spec.ttl_seconds, Some(60));
        assert_eq!(create.spec.run_strategy, Some(RunStrategy::RerunOnFailure));
        assert_eq!(create.spec.cpu.vcpus, Some(1));
        let root = &create.spec.disks[&Name::root_disk()];
        assert_eq!(root.source, DiskSource::Image("debian-13".parse().unwrap()));
    }

    #[test]
    fn a_sandbox_can_shape_its_root_disk_but_not_replace_it() {
        let create = sandbox(json!({
            "name": "job-1", "image": "debian-13", "ttlSeconds": 60,
            "spec": {
                "class": "pet",
                "runStrategy": "manual",
                "disks": { "root": { "source": { "image": "other" }, "size": 20 } },
            },
        }));
        let root = &create.spec.disks[&Name::root_disk()];
        assert_eq!(root.source, DiskSource::Image("debian-13".parse().unwrap()));
        assert_eq!(root.size, Some(GiB(20)));
        assert_eq!(create.spec.class, VmClass::Sandbox);
        assert_eq!(create.spec.run_strategy, Some(RunStrategy::Manual));
    }
}
