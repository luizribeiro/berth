mod moving;
mod snapshot;

use std::{collections::BTreeMap, net::SocketAddrV4};

use roost_auth::Signed;
use roost_caps::{BackendId, CpuLabel};
use roost_fleet_core::Decision;
use roost_fleet_core::VmRecord;
use roost_spec::{AbiPin, VmPhase, VmSpec};
use roost_types::{
    Blake3, Generation, GiB, Incarnation, Labels, LoginName, Mac, Name, NodeId, OperationId,
    Origins, Protocol, Sha256, UnixMillis, VmId, VolumeId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use moving::*;
pub use snapshot::*;

use crate::{
    ConnectQuery, ConsoleQuery, DeleteVmQuery, ExecQuery, List, ListQuery, LogQuery, Metadata,
    NoBody, NoPath, Operation, PowerQuery, ProjectQuery, Resource, Upgrade, VmPath, declare::ops,
    payload::json_payload,
};

const POWER: &str = "The power of a VM is not part of its spec.";

ops! {
    with: [moving, snapshot],
    target: Vm, runs_on: Host, guests: Granted;

    /// List the VMs that the caller may see
    VM_LIST: "vm.list" Get "/v1/vms"
        (NoPath, ListQuery, NoBody) -> List<Vm>
        { requires: VmRead, runs_on: Fanout }

    /// Show a VM
    VM_GET: "vm.get" Get "/v1/vms/{vm}"
        (VmPath, ProjectQuery, NoBody) -> Vm
        { requires: VmRead }

    /// Show which node holds a VM, in a record signed by that node
    VM_LOCATE: "vm.locate" Get "/v1/vms/{vm}/record"
        (VmPath, ProjectQuery, NoBody) -> Signed<VmRecord>
        { requires: VmRead, runs_on: Local }

    /// Stop and delete a VM
    VM_DELETE: "vm.delete" Delete "/v1/vms/{vm}"
        (VmPath, DeleteVmQuery, NoBody) -> Operation
        { requires: VmDelete, success: 202, manifest: "vms" }

    /// Start a VM
    VM_START: "vm.start" Post "/v1/vms/{vm}/start"
        (VmPath, PowerQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Shut a VM down
    VM_STOP: "vm.stop" Post "/v1/vms/{vm}/stop"
        (VmPath, PowerQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Shut a VM down and start it with its current spec
    VM_RESTART: "vm.restart" Post "/v1/vms/{vm}/restart"
        (VmPath, PowerQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Reset a VM without shutting it down
    VM_RESET: "vm.reset" Post "/v1/vms/{vm}/reset"
        (VmPath, PowerQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Pause a running VM in memory
    VM_PAUSE: "vm.pause" Post "/v1/vms/{vm}/pause"
        (VmPath, ProjectQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Resume a VM paused by a user
    VM_RESUME: "vm.resume" Post "/v1/vms/{vm}/resume"
        (VmPath, ProjectQuery, NoBody) -> Operation
        { requires: VmPower, success: 202, not_in_manifest: POWER }

    /// Release the lock of an operation that is stuck
    VM_UNLOCK: "vm.unlock" Post "/v1/vms/{vm}/unlock"
        (VmPath, ProjectQuery, NoBody) -> Vm
        {
            requires: VmUnlock,
            guests: Never,
            shown_by: VM_GET,
            not_in_manifest: "An operation is not a state.",
        }

    /// Read what the serial console has shown, also of a VM that is stopped
    VM_LOG: "vm.log" Get "/v1/vms/{vm}/log"
        (VmPath, LogQuery, NoBody) -> VmLog
        { requires: VmConsole }

    /// Inspect processes reported by the guest agent
    VM_PROCESSES: "vm.processes" Get "/v1/vms/{vm}/processes"
        (VmPath, ProjectQuery, NoBody) -> VmProcesses
        { requires: VmProcessRead, guests: Never }

    /// Attach to the serial console
    VM_CONSOLE: "vm.console" Get "/v1/vms/{vm}/console"
        (VmPath, ConsoleQuery, NoBody) -> Upgrade
        { requires: VmConsole, success: 101 }

    /// Run a command in the guest
    VM_EXEC: "vm.exec" Get "/v1/vms/{vm}/exec"
        (VmPath, ExecQuery, NoBody) -> Upgrade
        { requires: VmExec, success: 101 }

    /// Connect to a port in the guest
    VM_CONNECT: "vm.connect" Get "/v1/vms/{vm}/connect"
        (VmPath, ConnectQuery, NoBody) -> Upgrade
        { requires: VmConnect, success: 101 }
}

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
            disks: Vec::new(),
            nics: Vec::new(),
            forwards: Vec::new(),
            pending_restart: Vec::new(),
            expires_at: None,
            restart_at: None,
            lock: None,
            conditions: Vec::new(),
            missing: Vec::new(),
            cpu: None,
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

roost_types::keyed_enum!(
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
    #[serde(default)]
    pub disks: Vec<DiskStatus>,
    #[serde(default)]
    pub nics: Vec<NicStatus>,
    pub forwards: Vec<ForwardStatus>,
    /// Fields whose new value applies at the next restart.
    pub pending_restart: Vec<String>,
    pub expires_at: Option<UnixMillis>,
    /// When the node starts the VM again. The wait gets longer each time that the VM ends by itself.
    #[serde(default)]
    pub restart_at: Option<UnixMillis>,
    pub lock: Option<LockInfo>,
    pub conditions: Vec<Condition>,
    /// What VMs usually have, and this one does without. It is no fault, and the VM runs.
    pub missing: Vec<MissingCapability>,
    /// The processor of the node, if the guest sees all of it. A VM that runs may have been started
    /// with another `cpu.model` than its spec has now.
    pub cpu: Option<CpuLabel>,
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

/// The guest supplies every field except the incarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmProcesses {
    pub boot_id: String,
    pub incarnation: Incarnation,
    pub uptime_ms: u64,
    pub truncated: bool,
    pub processes: Vec<roost_types::GuestProcess>,
}

/// The last output of a serial console, at most 1 MiB.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VmLog {
    /// The run of the VM that it comes from.
    pub incarnation: Incarnation,
    /// As the guest wrote it, with everything that is meant for a terminal. What is no UTF-8 is
    /// replaced.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StopRecord {
    pub reason: StopReason,
    pub detail: String,
    pub incarnation: Incarnation,
    pub at: UnixMillis,
}

roost_types::keyed_enum!(StopReason {
    /// The guest shut itself down.
    Guest => "guest",
    GuestPanic => "guestPanic",
    Requested => "requested",
    /// Its time was up.
    Expired => "expired",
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
    /// Who logs in to the guest if its spec names no user, as its agent said last. Absent before the
    /// guest was ready once.
    #[serde(default)]
    pub user: Option<LoginName>,
    /// Why it is not there.
    #[serde(default)]
    pub reason: Option<String>,
    /// Since when it is in this state, as far as the node that runs the VM saw it.
    #[serde(default)]
    pub since: Option<UnixMillis>,
}

roost_types::keyed_enum!(
    #[derive(Default)]
    AgentState {
        /// Never seen since the VM started.
        #[default]
        Absent => "absent",
        /// The guest is still starting, and is to have one.
        Starting => "starting",
        /// It answers, and the guest is still starting.
        Connected => "connected",
        /// Connected, and the guest reported that it is ready.
        Ready => "ready",
        /// It answered once and does not any more, or not in a way that roost understands.
        Lost => "lost",
        Unknown => "unknown",
    } else Unknown
);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DiskStatus {
    pub name: Name,
    /// The guest sees it too, and it never changes. The names of the disks in a guest may.
    pub serial: String,
    /// Configured size in GiB, including the image minimum. Unknown until the image is on the node
    /// or while its overlay is read-only. A guest may see less until the next writable start.
    pub size: Option<GiB>,
    /// The volume that this disk is, if that stays when the VM is deleted. So does a disk that was
    /// taken out of the VM and came back before the VM had restarted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<VolumeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NicStatus {
    pub name: Name,
    /// The guest sees it too. It stays the same unless the spec gets another `mac`, or the VM another
    /// system that knows its network card from an earlier VM.
    pub mac: Mac,
    /// What the guest says that the addresses of the card are. Absent as long as nobody knows, and
    /// empty if the guest has booted and the card has none.
    #[serde(default)]
    pub addresses: Option<Vec<String>>,
}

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

/// A repeated request with the same id creates one VM. While the first one still runs, only the node
/// that got it knows of it, so send the second one there or wait for the first to end.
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
    /// A stopped VM can switch hardware only in a request of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_backend: Option<SwitchBackend>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchBackend {
    pub to: BackendId,
    /// EFI variable stores are specific to a firmware implementation.
    #[serde(default)]
    pub reset_efi: bool,
}

/// The clone gets a fresh identity and no grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloneVm {
    #[serde(default)]
    pub id: Option<VmId>,
    /// Also the host name of the copy, if its image has cloud-init.
    pub name: Name,
    /// The source's project when absent.
    #[serde(default)]
    pub project: Option<Name>,
    #[serde(default)]
    pub labels: Labels,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenameVm {
    /// Also the host name of the guest from its next start on, if it has cloud-init and
    /// `cloudInit.hostname` says nothing else.
    pub name: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanRequest {
    /// The id for the VM if an earlier request may have made it. Then only the node that has it is
    /// chosen, and there is no plan while one that could have it does not answer.
    #[serde(default)]
    pub id: Option<VmId>,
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

json_payload!(
    CloneVm,
    CreateVm,
    PatchVm,
    PlanReply,
    PlanRequest,
    RenameVm,
    VmCreated,
    VmLog,
    VmProcesses,
);
