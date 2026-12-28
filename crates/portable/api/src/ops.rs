//! Every route of the API. A route that is not here does not exist.

use roost_auth::{
    AclSpec, DeviceSpec, FleetSettings, GrantSpec, GroupSpec, GuestExposure, Privilege,
    ProjectSpec, RoleSpec, Signed, TargetKind, TokenSpec, UserSpec,
};
use roost_fleet_core::{
    CommitReply, OutcomeReply, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, VmRecord,
};
use roost_types::Name;
use serde_json::Value;

use crate::{
    AuthKind, Declaration, IfMatch, Manifest, Method, Op, OpScope, OpSpec,
    params::*,
    payload::{Bytes, NoBody, Payload, PayloadKind, Upgrade, json_schema},
    resources::*,
};

/// Privilege, target, guest exposure and scope have no defaults, so nobody can forget them.
macro_rules! ops {
    (@privilege Any) => { None };
    (@privilege $privilege:ident) => { Some(Privilege::$privilege) };
    ($(
        $name:ident: $id:literal $method:ident $path:literal
        ($params:ty, $query:ty, $body:ty) -> $reply:ty
        [$privilege:ident, $target:ident, $guest:ident, $scope:ident]
        $({ $($field:ident: $value:expr),* })?
        $summary:literal;
    )*) => {
        $(
            #[doc = $summary]
            pub const $name: Op<$params, $query, $body, $reply> = Op::new(const { &OpSpec {
                id: $id,
                method: Method::$method,
                path: $path,
                path_params: <$params as PathParams>::NAMES,
                path_schemas: <$params as PathParams>::schemas,
                privilege: ops!(@privilege $privilege),
                target: TargetKind::$target,
                guest: GuestExposure::$guest,
                scope: OpScope::$scope,
                body: <$body as Payload>::KIND,
                reply: <$reply as Payload>::KIND,
                shows_object: <$reply as Payload>::HAS_OBJECT,
                summary: $summary,
                query_schema: json_schema::<$query>,
                request_schema: <$body as Payload>::schema,
                response_schema: <$reply as Payload>::schema,
                $($($field: $value,)*)?
                ..like(Method::$method)
            } });
        )*

        pub static OPS: &[&OpSpec] = &[$($name.spec),*];
    };
}

const fn like(method: Method) -> OpSpec {
    OpSpec {
        id: "",
        method,
        path: "",
        path_params: &[],
        path_schemas: <NoPath as PathParams>::schemas,
        auth: AuthKind::Principal,
        privilege: None,
        uses: &[],
        alternate: None,
        target: TargetKind::System,
        guest: GuestExposure::Never,
        scope: OpScope::Local,
        version: match method {
            Method::Put | Method::Patch | Method::Delete => IfMatch::Optional,
            Method::Get | Method::Post => IfMatch::Never,
        },
        body: PayloadKind::Empty,
        reply: PayloadKind::Empty,
        shows_object: false,
        success: 200,
        summary: "",
        query_schema: json_schema::<NoQuery>,
        request_schema: <NoBody as Payload>::schema,
        response_schema: <NoBody as Payload>::schema,
    }
}

/// What a spec can name: images, volumes, storage pools, networks and nodes. And whether the VM may run
/// VMs of its own.
const SPEC_USES: &[Privilege] = &[
    Privilege::ImageUse,
    Privilege::VolumeUse,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
    Privilege::NodeTarget,
];

/// What a changed spec can name, and `vm.credentials` if it changes who gets into the guest.
const CHANGE_USES: &[Privilege] = &[
    Privilege::VmPower,
    Privilege::VmCredentials,
    Privilege::ImageUse,
    Privilege::VolumeUse,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
    Privilege::NodeTarget,
];

/// Whoever has a copy of a VM sees everything on its disks, and can let others into it. So reading
/// the VM is not enough.
const CLONE_USES: &[Privilege] = &[
    Privilege::VmConfigure,
    Privilege::VmCredentials,
    Privilege::VmCreate,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
];

const MOVE_USES: &[Privilege] = &[
    Privilege::VmCredentials,
    Privilege::VmPower,
    Privilege::VmCreate,
    Privilege::NodeTarget,
    Privilege::StorageUse,
    Privilege::NetworkUse,
    Privilege::NetworkExpose,
    Privilege::VmNest,
];

/// A name can be what others already call a VM, so taking one is like making a VM.
const RENAME_USES: &[Privilege] = &[Privilege::VmCreate];
/// Whoever has another copy of a VM sees everything that was on its disks, and can let others into it.
const RESTORE_USES: &[Privilege] = CLONE_USES;

/// Whoever may manage a user's keys may also invite a device of that user.
const DEVICE_INVITE: Option<(TargetKind, Privilege)> =
    Some((TargetKind::Key, Privilege::KeyManage));

ops! {
    VERSION_GET: "version.get" Get "/v1/version"
        (NoPath, NoQuery, NoBody) -> Version
        [Any, System, SelfOnly, Local] { auth: AuthKind::Public }
        "Show the Roost version and API version";

    OPENAPI_GET: "openapi.get" Get "/v1/openapi.json"
        (NoPath, NoQuery, NoBody) -> Value
        [Any, System, Never, Local] { auth: AuthKind::Public }
        "Show the OpenAPI document";

    WHOAMI_GET: "whoami.get" Get "/v1/whoami"
        (NoPath, NoQuery, NoBody) -> WhoAmI
        [Any, System, SelfOnly, Local]
        "Show who the caller is";

    VM_LIST: "vm.list" Get "/v1/vms"
        (NoPath, ListQuery, NoBody) -> List<Vm>
        [VmRead, Vm, Granted, Fanout]
        "List the VMs that the caller may see";

    VM_CREATE: "vm.create" Post "/v1/vms"
        (NoPath, NoQuery, CreateVm) -> VmCreated
        [VmCreate, Vm, Granted, Place] { success: 202, uses: SPEC_USES }
        "Create a VM on the node that placement chooses";

    VM_PUT: "vm.put" Put "/v1/vms/{vm}"
        (VmPath, PutQuery, PutVm) -> Applied<Vm>
        [VmConfigure, Vm, Never, Host] { uses: CHANGE_USES }
        "Replace the spec of a VM that exists";

    VM_GET: "vm.get" Get "/v1/vms/{vm}"
        (VmPath, ProjectQuery, NoBody) -> Vm
        [VmRead, Vm, Granted, Host]
        "Show a VM";

    VM_LOCATE: "vm.locate" Get "/v1/vms/{vm}/record"
        (VmPath, ProjectQuery, NoBody) -> Signed<VmRecord>
        [VmRead, Vm, Granted, Local]
        "Show which node holds a VM, in a record signed by that node";

    VM_PATCH: "vm.patch" Patch "/v1/vms/{vm}"
        (VmPath, PutQuery, PatchVm) -> Applied<Vm>
        [VmConfigure, Vm, Never, Host] { uses: CHANGE_USES }
        "Change part of a VM";

    VM_DELETE: "vm.delete" Delete "/v1/vms/{vm}"
        (VmPath, DeleteVmQuery, NoBody) -> Operation
        [VmDelete, Vm, Granted, Host] { success: 202 }
        "Stop and delete a VM";

    VM_START: "vm.start" Post "/v1/vms/{vm}/start"
        (VmPath, PowerQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Start a VM";

    VM_STOP: "vm.stop" Post "/v1/vms/{vm}/stop"
        (VmPath, PowerQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Shut a VM down";

    VM_RESTART: "vm.restart" Post "/v1/vms/{vm}/restart"
        (VmPath, PowerQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Shut a VM down and start it with its current spec";

    VM_RESET: "vm.reset" Post "/v1/vms/{vm}/reset"
        (VmPath, PowerQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Reset a VM without shutting it down";

    VM_PAUSE: "vm.pause" Post "/v1/vms/{vm}/pause"
        (VmPath, ProjectQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Pause a running VM in memory";

    VM_RESUME: "vm.resume" Post "/v1/vms/{vm}/resume"
        (VmPath, ProjectQuery, NoBody) -> Operation
        [VmPower, Vm, Granted, Host] { success: 202 }
        "Resume a VM paused by a user";

    VM_UNLOCK: "vm.unlock" Post "/v1/vms/{vm}/unlock"
        (VmPath, ProjectQuery, NoBody) -> Vm
        [VmUnlock, Vm, Never, Host]
        "Release the lock of an operation that is stuck";

    VM_RENAME: "vm.rename" Post "/v1/vms/{vm}/rename"
        (VmPath, ProjectQuery, RenameVm) -> Vm
        [VmConfigure, Vm, Never, Host] { uses: RENAME_USES }
        "Give a VM another name";
    VM_BACKUP: "vm.backup" Post "/v1/vms/{vm}/backup"
        (VmPath, ProjectQuery, BackupVm) -> Operation
        [BackupCreate, Vm, Never, Host] { success: 202, uses: &[Privilege::VmPower] }
        "Back up a stopped VM into a directory of its node";

    VM_RESTORE: "vm.restore" Post "/v1/vms/{vm}/restore"
        (VmPath, ProjectQuery, RestoreVm) -> Operation
        [BackupRestore, Vm, Never, Host] {
            success: 202,
            uses: &[Privilege::VmConfigure, Privilege::VmCredentials]
        }
        "Give a stopped VM the disks of one of its backups";

    VM_SNAPSHOT_LIST: "vm.snapshot.list" Get "/v1/vms/{vm}/snapshots"
        (VmPath, ProjectQuery, NoBody) -> VmSnapshots
        [VmRead, Vm, Never, Host]
        "List local disk snapshots of one VM";

    VM_SNAPSHOT_CREATE: "vm.snapshot.create" Post "/v1/vms/{vm}/snapshots"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        [BackupCreate, Vm, Never, Host] {
            success: 202,
            version: IfMatch::Required,
            uses: &[Privilege::VmCredentials, Privilege::StorageUse]
        }
        "Save the disks and EFI variables of a stopped VM on its node";

    VM_SNAPSHOT_RESTORE: "vm.snapshot.restore" Post "/v1/vms/{vm}/snapshots/restore"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        [BackupRestore, Vm, Never, Host] {
            success: 202,
            version: IfMatch::Required,
            uses: &[Privilege::VmConfigure, Privilege::VmPower, Privilege::VmCredentials, Privilege::StorageUse]
        }
        "Restore the disks and EFI variables of a stopped VM from a local snapshot";

    VM_SNAPSHOT_DELETE: "vm.snapshot.delete" Post "/v1/vms/{vm}/snapshots/delete"
        (VmPath, ProjectQuery, SnapshotVm) -> Operation
        [VmConfigure, Vm, Never, Host] {
            success: 202,
            version: IfMatch::Required,
            uses: &[Privilege::VmCredentials]
        }
        "Delete a local disk snapshot of one VM";

    VM_MOVE: "vm.move" Post "/v1/vms/{vm}/move"
        (VmPath, ProjectQuery, MoveVm) -> MoveReply
        [VmConfigure, Vm, Never, Host] { uses: MOVE_USES }
        "Move a stopped VM to another node";

    VM_CLONE: "vm.clone" Post "/v1/vms/{vm}/clone"
        (VmPath, ProjectQuery, CloneVm) -> VmCreated
        [VmRead, Vm, Never, Host] {
            success: 202,
            uses: CLONE_USES
        }
        "Copy a stopped VM under a new identity";

    VM_CONSOLE: "vm.console" Get "/v1/vms/{vm}/console"
        (VmPath, ConsoleQuery, NoBody) -> Upgrade
        [VmConsole, Vm, Granted, Host] { success: 101 }
        "Attach to the serial console";

    VM_LOG: "vm.log" Get "/v1/vms/{vm}/log"
        (VmPath, LogQuery, NoBody) -> VmLog
        [VmConsole, Vm, Granted, Host]
        "Read what the serial console has shown, also of a VM that is stopped";

    VM_PROCESSES: "vm.processes" Get "/v1/vms/{vm}/processes"
        (VmPath, ProjectQuery, NoBody) -> VmProcesses
        [VmProcessRead, Vm, Never, Host]
        "Inspect processes reported by the guest agent";

    VM_EXEC: "vm.exec" Get "/v1/vms/{vm}/exec"
        (VmPath, ExecQuery, NoBody) -> Upgrade
        [VmExec, Vm, Granted, Host] { success: 101 }
        "Run a command in the guest";

    VM_CONNECT: "vm.connect" Get "/v1/vms/{vm}/connect"
        (VmPath, ConnectQuery, NoBody) -> Upgrade
        [VmConnect, Vm, Granted, Host] { success: 101 }
        "Connect to a port in the guest";

    PLACEMENT_PLAN: "placement.plan" Post "/v1/placement/plan"
        (NoPath, NoQuery, PlanRequest) -> PlanReply
        [VmCreate, Vm, Granted, Local] { uses: SPEC_USES }
        "Show where a VM would run, and why";

    IMAGE_LIST: "image.list" Get "/v1/images"
        (NoPath, ListQuery, NoBody) -> List<Image>
        [ImageRead, Image, Never, Fanout]
        "List images";

    IMAGE_GET: "image.get" Get "/v1/images/{image}"
        (ImagePath, ProjectQuery, NoBody) -> Image
        [ImageRead, Image, Never, Local]
        "Show an image";

    IMAGE_PUT: "image.put" Put "/v1/images/{image}"
        (ImagePath, PutQuery, PutRequest<ImageSpec>) -> Applied<Image>
        [ImageImport, Image, Never, Local] { uses: &[Privilege::StorageUse] }
        "Create or replace an image";

    IMAGE_DELETE: "image.delete" Delete "/v1/images/{image}"
        (ImagePath, DeleteQuery, NoBody) -> NoBody
        [ImageDelete, Image, Never, Local] { success: 204 }
        "Delete an image";

    IMAGE_IMPORT: "image.import" Post "/v1/images/{image}/content"
        (ImagePath, ImportQuery, Bytes) -> Image
        [ImageImport, Image, Never, Local] { success: 201, version: IfMatch::Optional, uses: &[Privilege::StorageUse] }
        "Upload an image";

    IMAGE_CONVERT: "image.convert" Post "/v1/images/{image}/convert"
        (ImagePath, NoQuery, ConvertImage) -> Image
        [ImageImport, Image, Never, Local] { success: 201, uses: &[Privilege::ImageRead, Privilege::ImageUse, Privilege::StorageUse] }
        "Convert a pinned local image into a new name without overwriting anything";

    IMAGE_EXPORT: "image.export" Get "/v1/images/{image}/content"
        (ImagePath, ExportQuery, NoBody) -> Bytes
        [ImageRead, Image, Never, Local] { uses: &[Privilege::ImageUse] }
        "Download a named image at its expected digest";

    IMAGE_CONTENT: "image.content" Get "/v1/images/by-digest/{sha256}/content"
        (DigestPath, ContentQuery, NoBody) -> Bytes
        [NodeRpc, Image, Never, Local] { auth: AuthKind::Node }
        "Download an image to another node";

    VOLUME_LIST: "volume.list" Get "/v1/volumes"
        (NoPath, ListQuery, NoBody) -> List<Volume>
        [VolumeRead, Volume, Never, Local]
        "List volumes";

    VOLUME_GET: "volume.get" Get "/v1/volumes/{volume}"
        (VolumePath, ProjectQuery, NoBody) -> Volume
        [VolumeRead, Volume, Never, Local]
        "Show a volume";

    VOLUME_PUT: "volume.put" Put "/v1/volumes/{volume}"
        (VolumePath, PutQuery, PutRequest<VolumeSpec>) -> Applied<Volume>
        [VolumeCreate, Volume, Never, Local] { uses: &[Privilege::StorageUse] }
        "Create or replace a volume";

    VOLUME_DELETE: "volume.delete" Delete "/v1/volumes/{volume}"
        (VolumePath, DeleteQuery, NoBody) -> NoBody
        [VolumeDelete, Volume, Never, Local] { success: 204 }
        "Delete a volume";

    STORAGE_LIST: "storage.list" Get "/v1/storage-pools"
        (NoPath, ListQuery, NoBody) -> List<StoragePool>
        [StorageRead, Storage, Never, Local]
        "List storage pools";

    STORAGE_GET: "storage.get" Get "/v1/storage-pools/{pool}"
        (PoolPath, ProjectQuery, NoBody) -> StoragePool
        [StorageRead, Storage, Never, Local]
        "Show a storage pool";

    STORAGE_PUT: "storage.put" Put "/v1/storage-pools/{pool}"
        (PoolPath, PutQuery, PutRequest<StoragePoolSpec>) -> Applied<StoragePool>
        [StorageModify, Storage, Never, Local]
        "Create or replace a storage pool";

    STORAGE_DELETE: "storage.delete" Delete "/v1/storage-pools/{pool}"
        (PoolPath, DeleteQuery, NoBody) -> NoBody
        [StorageModify, Storage, Never, Local] { success: 204 }
        "Delete a storage pool";

    TELEMETRY_LIST: "telemetry.list" Get "/v1/telemetry"
        (NoPath, ProjectQuery, NoBody) -> Telemetry
        [VmRead, Vm, Never, Local]
        "Sample local VMs visible to the caller and, with node.read, the host";

    NODE_LIST: "node.list" Get "/v1/nodes"
        (NoPath, ListQuery, NoBody) -> List<Node>
        [NodeRead, Node, Never, Fanout]
        "List nodes";

    NODE_GET: "node.get" Get "/v1/nodes/{node}"
        (NodePath, ProjectQuery, NoBody) -> Node
        [NodeRead, Node, Never, Local]
        "Show a node";

    NODE_PUT: "node.put" Put "/v1/nodes/{node}"
        (NodePath, PutQuery, PutRequest<NodeSpec>) -> Applied<Node>
        [FleetModify, Node, Never, Home]
        "Change what the fleet says about a node";

    NODE_DELETE: "node.delete" Delete "/v1/nodes/{node}"
        (NodePath, DeleteQuery, NoBody) -> NoBody
        [FleetModify, Node, Never, Home] { success: 204 }
        "Remove a node from the fleet";

    NODE_SETTINGS_GET: "node.settings.get" Get "/v1/nodes/{node}/settings"
        (NodePath, NoQuery, NoBody) -> NodeSettingsObject
        [NodeRead, Node, Never, Host]
        "Show the settings of a node";

    NODE_SETTINGS_PUT: "node.settings.put" Put "/v1/nodes/{node}/settings"
        (NodePath, PutQuery, PutRequest<NodeSettings>) -> Applied<NodeSettingsObject>
        [NodeModify, Node, Never, Host]
        "Replace the settings of a node";

    NODE_SYSTEM: "node.system" Post "/v1/nodes/{node}/system"
        (NodePath, NoQuery, SystemAction) -> NoBody
        [NodeModify, Node, Never, Host] { success: 204 }
        "Begin to update or roll back a node running the Roost appliance";

    PROJECT_LIST: "project.list" Get "/v1/access/projects"
        (NoPath, ListQuery, NoBody) -> List<Project>
        [ProjectRead, Project, Never, Local]
        "List projects";

    PROJECT_GET: "project.get" Get "/v1/access/projects/{name}"
        (NamePath, NoQuery, NoBody) -> Project
        [ProjectRead, Project, Never, Local]
        "Show a project";

    PROJECT_PUT: "project.put" Put "/v1/access/projects/{name}"
        (NamePath, PutQuery, PutRequest<ProjectSpec>) -> Applied<Project>
        [ProjectModify, Project, Never, Home]
        "Create or replace a project";

    PROJECT_DELETE: "project.delete" Delete "/v1/access/projects/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [ProjectModify, Project, Never, Home] { success: 204 }
        "Delete a project";

    SETTINGS_SHOW: "settings.show" Get "/v1/access/projects/{name}/settings"
        (NamePath, SettingsQuery, NoBody) -> SettingsInForce
        [ProjectRead, Project, Never, Host]
        "Show which defaults and limits count for the VMs of a project, and who set them";

    USER_LIST: "user.list" Get "/v1/access/users"
        (NoPath, ListQuery, NoBody) -> List<User>
        [AccessRead, Access, Never, Local]
        "List users";

    USER_GET: "user.get" Get "/v1/access/users/{name}"
        (NamePath, NoQuery, NoBody) -> User
        [AccessRead, Access, Never, Local]
        "Show a user";

    USER_PUT: "user.put" Put "/v1/access/users/{name}"
        (NamePath, PutQuery, PutRequest<UserSpec>) -> Applied<User>
        [AccessModify, Access, Never, Home]
        "Create or replace a user";

    USER_DELETE: "user.delete" Delete "/v1/access/users/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [AccessModify, Access, Never, Home] { success: 204 }
        "Delete a user";

    GROUP_LIST: "group.list" Get "/v1/access/groups"
        (NoPath, ListQuery, NoBody) -> List<Group>
        [AccessRead, Access, Never, Local]
        "List groups";

    GROUP_GET: "group.get" Get "/v1/access/groups/{name}"
        (NamePath, NoQuery, NoBody) -> Group
        [AccessRead, Access, Never, Local]
        "Show a group";

    GROUP_PUT: "group.put" Put "/v1/access/groups/{name}"
        (NamePath, PutQuery, PutRequest<GroupSpec>) -> Applied<Group>
        [AccessModify, Access, Never, Home]
        "Create or replace a group";

    GROUP_DELETE: "group.delete" Delete "/v1/access/groups/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [AccessModify, Access, Never, Home] { success: 204 }
        "Delete a group";

    ROLE_LIST: "role.list" Get "/v1/access/roles"
        (NoPath, ListQuery, NoBody) -> List<Role>
        [AccessRead, Access, Never, Local]
        "List roles";

    ROLE_GET: "role.get" Get "/v1/access/roles/{name}"
        (NamePath, NoQuery, NoBody) -> Role
        [AccessRead, Access, Never, Local]
        "Show a role";

    ROLE_PUT: "role.put" Put "/v1/access/roles/{name}"
        (NamePath, PutQuery, PutRequest<RoleSpec>) -> Applied<Role>
        [AccessModify, Access, Never, Home]
        "Create or replace a role";

    ROLE_DELETE: "role.delete" Delete "/v1/access/roles/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [AccessModify, Access, Never, Home] { success: 204 }
        "Delete a role";

    ACL_LIST: "acl.list" Get "/v1/access/acl"
        (NoPath, ListQuery, NoBody) -> List<AclEntry>
        [AccessRead, Access, Never, Local]
        "List ACL entries";

    ACL_GET: "acl.get" Get "/v1/access/acl/{name}"
        (NamePath, NoQuery, NoBody) -> AclEntry
        [AccessRead, Access, Never, Local]
        "Show an ACL entry";

    ACL_PUT: "acl.put" Put "/v1/access/acl/{name}"
        (NamePath, PutQuery, PutRequest<AclSpec>) -> Applied<AclEntry>
        [AccessModify, Access, Never, Home]
        "Create or replace an ACL entry";

    ACL_DELETE: "acl.delete" Delete "/v1/access/acl/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [AccessModify, Access, Never, Home] { success: 204 }
        "Delete an ACL entry";

    GRANT_LIST: "grant.list" Get "/v1/access/grants"
        (NoPath, ListQuery, NoBody) -> List<Grant>
        [GrantRead, Grant, Never, Local]
        "List grants";

    GRANT_GET: "grant.get" Get "/v1/access/grants/{name}"
        (NamePath, NoQuery, NoBody) -> Grant
        [GrantRead, Grant, Never, Local]
        "Show a grant";

    GRANT_PUT: "grant.put" Put "/v1/access/grants/{name}"
        (NamePath, PutQuery, PutRequest<GrantSpec>) -> Applied<Grant>
        [GrantModify, Grant, Never, Home] { uses: &[Privilege::GrantBind] }
        "Create or replace a grant";

    GRANT_DELETE: "grant.delete" Delete "/v1/access/grants/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [GrantModify, Grant, Never, Home] { success: 204 }
        "Delete a grant";

    TOKEN_LIST: "token.list" Get "/v1/access/tokens"
        (NoPath, ListQuery, NoBody) -> List<Token>
        [KeyRead, Key, Never, Local]
        "List API tokens";

    TOKEN_GET: "token.get" Get "/v1/access/tokens/{name}"
        (NamePath, NoQuery, NoBody) -> Token
        [KeyRead, Key, Never, Local]
        "Show an API token";

    TOKEN_PUT: "token.put" Put "/v1/access/tokens/{name}"
        (NamePath, PutQuery, PutKey<TokenSpec>) -> Applied<Token>
        [KeyManage, Key, Never, Home]
        "Create or replace an API token";

    TOKEN_DELETE: "token.delete" Delete "/v1/access/tokens/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [KeyManage, Key, Never, Home] { success: 204 }
        "Revoke an API token for good and free its name";

    DEVICE_LIST: "device.list" Get "/v1/access/devices"
        (NoPath, ListQuery, NoBody) -> List<Device>
        [KeyRead, Key, Never, Local]
        "List devices";

    DEVICE_GET: "device.get" Get "/v1/access/devices/{name}"
        (NamePath, NoQuery, NoBody) -> Device
        [KeyRead, Key, Never, Local]
        "Show a device";

    DEVICE_PUT: "device.put" Put "/v1/access/devices/{name}"
        (NamePath, PutQuery, PutKey<DeviceSpec>) -> Applied<Device>
        [KeyManage, Key, Never, Home]
        "Create or replace a device";

    DEVICE_DELETE: "device.delete" Delete "/v1/access/devices/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [KeyManage, Key, Never, Home] { success: 204 }
        "Revoke a device for good and free its name";

    KEY_REVOKE: "key.revoke" Post "/v1/access/keys/{key}/revoke"
        (KeyPath, RevokeQuery, NoBody) -> Applied<RevokedKey>
        [KeyManage, Key, Never, Home]
        "Revoke the key of a device or a token for good";

    ACCESS_EFFECTIVE: "access.effective" Get "/v1/access/effective"
        (NoPath, EffectiveQuery, NoBody) -> EffectiveAccess
        [Any, Access, Never, Local]
        "Show what a user or token may do at a path";

    RELAY_LIST: "relay.list" Get "/v1/fleet/relays"
        (NoPath, ListQuery, NoBody) -> List<Relay>
        [RelayRead, Relay, Never, Local]
        "List relays";

    RELAY_GET: "relay.get" Get "/v1/fleet/relays/{name}"
        (NamePath, NoQuery, NoBody) -> Relay
        [RelayRead, Relay, Never, Local]
        "Show a relay";

    RELAY_PUT: "relay.put" Put "/v1/fleet/relays/{name}"
        (NamePath, PutQuery, PutRequest<RelaySpec>) -> Applied<Relay>
        [RelayModify, Relay, Never, Home]
        "Create or replace a relay";

    RELAY_DELETE: "relay.delete" Delete "/v1/fleet/relays/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [RelayModify, Relay, Never, Home] { success: 204 }
        "Delete a relay";

    FLEET_GET: "fleet.get" Get "/v1/fleet"
        (NoPath, NoQuery, NoBody) -> Fleet
        [FleetRead, Fleet, Never, Local]
        "Show the fleet this node belongs to";

    FLEET_SETTINGS_GET: "fleet.settings.get" Get "/v1/fleet/settings"
        (NoPath, NoQuery, NoBody) -> FleetSettingsObject
        [FleetRead, Fleet, Never, Local]
        "Show the defaults and limits of the fleet";

    FLEET_SETTINGS_PUT: "fleet.settings.put" Put "/v1/fleet/settings"
        (NoPath, PutQuery, PutRequest<FleetSettings>) -> Applied<FleetSettingsObject>
        [FleetModify, Fleet, Never, Home]
        "Replace the defaults and limits of the fleet";

    ROSTER_GET: "roster.get" Get "/v1/fleet/roster"
        (NoPath, RosterQuery, NoBody) -> RosterPage
        [FleetRead, Fleet, Never, Local]
        "Show the signed changes of the fleet";

    ROSTER_APPEND: "roster.append" Post "/v1/fleet/roster"
        (NoPath, NoQuery, AppendChange) -> RosterHead
        [Any, Fleet, Never, Local] { auth: AuthKind::Authority }
        "Take in a change or a removal that an authority signed";

    FLEET_CLAIM: "fleet.claim" Post "/v1/fleet/claim"
        (NoPath, NoQuery, ClaimFleet) -> Fleet
        [FleetModify, Fleet, Never, Local] { auth: AuthKind::LocalAdmin }
        "Give this node's new fleet its first administrator";

    FLEET_JOIN: "fleet.join" Post "/v1/fleet/join"
        (NoPath, NoQuery, JoinFleet) -> Fleet
        [NodeModify, Node, Never, Local] { auth: AuthKind::LocalAdmin }
        "Move this node into the fleet that issued an invite";

    INVITE_LIST: "invite.list" Get "/v1/fleet/invites"
        (NoPath, NoQuery, NoBody) -> List<Invite>
        [FleetModify, Fleet, Never, Home] { alternate: DEVICE_INVITE }
        "List invites";

    INVITE_CREATE: "invite.create" Post "/v1/fleet/invites"
        (NoPath, NoQuery, CreateInvite) -> Invite
        [FleetModify, Fleet, Never, Home] { success: 201, alternate: DEVICE_INVITE }
        "Announce an invite signed by an authority";

    INVITE_DELETE: "invite.delete" Delete "/v1/fleet/invites/{invite}"
        (InvitePath, NoQuery, NoBody) -> NoBody
        [FleetModify, Fleet, Never, Home] { success: 204, version: IfMatch::Never, alternate: DEVICE_INVITE }
        "Revoke an invite";

    INVITE_ACCEPT: "invite.accept" Post "/v1/fleet/accept"
        (NoPath, NoQuery, AcceptInvite) -> RosterPage
        [Any, Fleet, Never, Home] { auth: AuthKind::Invite }
        "Join the fleet with an invite";

    BACKUP_LIST: "backup.list" Get "/v1/backups"
        (NoPath, BackupQuery, NoBody) -> List<Backup>
        [BackupRead, Backup, Never, Fanout]
        "List backups";

    BACKUP_OPEN: "backup.open" Post "/v1/nodes/{node}/backups/{backup}/open"
        (BackupPath, NoQuery, NoBody) -> OpenedBackup
        [BackupRestore, Backup, Never, Host]
        "Get what a recovery key opens, and where to send the key of the backup";

    BACKUP_RESTORE: "backup.restore" Post "/v1/nodes/{node}/backups/{backup}/restore"
        (BackupPath, NoQuery, RestoreBackup) -> VmCreated
        [BackupRestore, Backup, Never, Host] { success: 202, uses: RESTORE_USES }
        "Make another VM with the disks of a backup";

    BACKUP_DELETE: "backup.delete" Delete "/v1/nodes/{node}/backups/{backup}"
        (BackupPath, NoQuery, NoBody) -> NoBody
        [BackupDelete, Backup, Never, Host] { success: 204, version: IfMatch::Never }
        "Delete a backup that is old enough";

    BACKUP_KEY_LIST: "backup.key.list" Get "/v1/backup-keys"
        (NoPath, ListQuery, NoBody) -> List<BackupKey>
        [FleetRead, Fleet, Never, Local]
        "List the recovery keys, as far as the fleet knows them";

    BACKUP_KEY_GET: "backup.key.get" Get "/v1/backup-keys/{name}"
        (NamePath, NoQuery, NoBody) -> BackupKey
        [FleetRead, Fleet, Never, Local]
        "Show the public half of a recovery key";

    BACKUP_KEY_PUT: "backup.key.put" Put "/v1/backup-keys/{name}"
        (NamePath, PutQuery, PutRequest<BackupKeySpec>) -> Applied<BackupKey>
        [FleetModify, Fleet, Never, Home]
        "Create or replace a recovery key; later backups open with it";

    BACKUP_KEY_DELETE: "backup.key.delete" Delete "/v1/backup-keys/{name}"
        (NamePath, DeleteQuery, NoBody) -> NoBody
        [FleetModify, Fleet, Never, Home] { success: 204 }
        "Take back a recovery key; it still opens earlier backups";

    OPERATION_LIST: "operation.list" Get "/v1/operations"
        (NoPath, ListQuery, NoBody) -> List<Operation>
        [OperationRead, Operation, Granted, Fanout]
        "List recent operations";

    OPERATION_GET: "operation.get" Get "/v1/operations/{operation}"
        (OperationPath, OperationQuery, NoBody) -> Operation
        [OperationRead, Operation, Granted, Host]
        "Show an operation";

    EVENT_WATCH: "event.watch" Get "/v1/events"
        (NoPath, EventQuery, NoBody) -> Event
        [VmRead, Vm, Never, Local]
        "Follow changes as they happen";

    AUDIT_LIST: "audit.list" Get "/v1/audit"
        (NoPath, AuditQuery, NoBody) -> List<AuditRecord>
        [AuditRead, Audit, Never, Fanout]
        "List authorization decisions";

    SELF_GET: "self.get" Get "/v1/self"
        (NoPath, NoQuery, NoBody) -> SelfInfo
        [SelfRead, Workload, SelfOnly, Local]
        "Show the calling VM";

    SELF_METADATA: "self.metadata" Get "/v1/self/metadata"
        (NoPath, NoQuery, NoBody) -> SelfMetadata
        [SelfRead, Workload, SelfOnly, Local]
        "Show the metadata of the calling VM";

    SELF_QUOTA: "self.quota" Get "/v1/self/quota"
        (NoPath, NoQuery, NoBody) -> Quota
        [SelfRead, Workload, SelfOnly, Local]
        "Show what the calling VM may still create";

    SELF_READY: "self.ready" Post "/v1/self/ready"
        (NoPath, NoQuery, NoBody) -> NoBody
        [SelfWrite, Workload, SelfOnly, Local] { success: 204 }
        "Report that the calling VM is ready";

    SELF_DELETE: "self.delete" Delete "/v1/self"
        (NoPath, NoQuery, NoBody) -> Operation
        [SelfDelete, Workload, SelfOnly, Local] { success: 202, version: IfMatch::Never }
        "Delete the calling VM";

    NODERPC_QUOTE: "noderpc.quote" Post "/v1/node/quote"
        (NoPath, NoQuery, QuoteRequest) -> QuoteReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Ask whether this node can take a VM";

    NODERPC_RESERVE: "noderpc.reserve" Post "/v1/node/reserve"
        (NoPath, NoQuery, ReserveRequest) -> ReserveReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Hold capacity on this node";

    NODERPC_COMMIT: "noderpc.commit" Post "/v1/node/commit"
        (NoPath, NoQuery, CommitRequest) -> CommitReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Turn a reservation into a VM";

    NODERPC_RELEASE: "noderpc.release" Post "/v1/node/release"
        (NoPath, NoQuery, ReleaseRequest) -> NoBody
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node, success: 204 }
        "Give a reservation back";

    NODERPC_OUTCOME: "noderpc.outcome" Post "/v1/node/outcome"
        (NoPath, NoQuery, OutcomeRequest) -> OutcomeReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Ask what became of a commit";

    NODERPC_ADVERT: "noderpc.advert" Post "/v1/node/advert"
        (NoPath, NoQuery, NoBody) -> AdvertReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Ask a node what it offers";

    NODERPC_CREATED: "noderpc.created" Post "/v1/node/created"
        (NoPath, NoQuery, ReserveRequest) -> VmCreated
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Show a new VM to the node that placed it, which proves for whom";

    NODERPC_ROSTER: "noderpc.roster" Post "/v1/node/roster"
        (NoPath, NoQuery, RosterSync) -> RosterPage
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Exchange the signed changes that the other node lacks";

    NODERPC_LOCATE: "noderpc.locate" Post "/v1/node/locate"
        (NoPath, NoQuery, LocateRequest) -> LocateReply
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Ask a node which VMs it holds under an id or a name";

    NODERPC_MOVE: "noderpc.move" Get "/v1/node/move"
        (NoPath, NoQuery, NoBody) -> Upgrade
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node, success: 101 }
        "Transfer a stopped VM between nodes";

    NODERPC_PROJECT: "noderpc.project" Post "/v1/node/project"
        (NoPath, NoQuery, AskProject) -> ProjectContents
        [NodeRpc, Node, Never, Local] { auth: AuthKind::Node }
        "Ask a node what it has in a project that is about to be deleted";

    NODERPC_LEASE: "noderpc.lease" Post "/v1/node/lease"
        (NoPath, NoQuery, LeaseRequest) -> LeaseReply
        [NodeRpc, Grant, Never, Home] { auth: AuthKind::Node }
        "Take capacity out of a guest's grant";

    NODERPC_SETTLE: "noderpc.settle" Post "/v1/node/settle"
        (NoPath, NoQuery, SettleRequest) -> NoBody
        [NodeRpc, Grant, Never, Home] { auth: AuthKind::Node, success: 204 }
        "Report where a leased VM was created";

    NODERPC_UNLEASE: "noderpc.unlease" Post "/v1/node/unlease"
        (NoPath, NoQuery, UnleaseRequest) -> NoBody
        [NodeRpc, Grant, Never, Home] { auth: AuthKind::Node, success: 204 }
        "Return leased capacity";
}

/// Resources with the same list, get, put and delete operations in the CLI and manifests.
pub trait Collection: Sized {
    type Spec;
    type Path: PathParams;
    type Query;
    type Body: From<PutRequest<Self::Spec>>;

    const LIST: Op<NoPath, ListQuery, NoBody, List<Self>>;
    const GET: Op<Self::Path, Self::Query, NoBody, Self>;
    const PUT: Op<Self::Path, PutQuery, Self::Body, Applied<Self>>;
    const DELETE: Op<Self::Path, DeleteQuery, NoBody, NoBody>;
}

macro_rules! collections {
    ($($resource:ident($spec:ty, $path:ty, $query:ty, $body:ident):
        $list:ident $get:ident $put:ident $delete:ident;)*) => {
        $(impl Collection for $resource {
            type Spec = $spec;
            type Path = $path;
            type Query = $query;
            type Body = $body<$spec>;

            const LIST: Op<NoPath, ListQuery, NoBody, List<Self>> = $list;
            const GET: Op<Self::Path, Self::Query, NoBody, Self> = $get;
            const PUT: Op<Self::Path, PutQuery, Self::Body, Applied<Self>> = $put;
            const DELETE: Op<Self::Path, DeleteQuery, NoBody, NoBody> = $delete;
        })*

        impl OpSpec {
            /// Only these whole-object operations can be authorized by a manifest entry.
            pub fn manifest_kind(&self) -> Option<Kind> {
                let is = |op: &OpSpec| op.id == self.id;
                $(if is($put.spec) || is($delete.spec) {
                    return Some(Kind::$resource);
                })*
                if is(VM_PUT.spec) || is(VM_DELETE.spec) {
                    Some(Kind::Vm)
                } else if is(NODE_SETTINGS_PUT.spec) {
                    Some(Kind::NodeSettings)
                } else if is(FLEET_SETTINGS_PUT.spec) {
                    Some(Kind::FleetSettings)
                } else {
                    None
                }
            }
        }

        impl Manifest {
            /// Compare the values after the same defaults and strict parsing as the PUT handler.
            pub fn declares_put(
                &self,
                kind: Kind,
                project: Option<&Name>,
                name: &Name,
                body: &[u8],
            ) -> Result<Declaration<'_>, serde_json::Error> {
                use serde_json::from_slice;
                Ok(match kind {
                    $(Kind::$resource => {
                        // A key's binding is its approval, checked separately by the home node.
                        let body = from_slice::<$body<$spec>>(body)?;
                        let put = PutRequest { labels: body.labels, spec: body.spec };
                        self.declares(kind, project, name, &put)
                    })*
                    Kind::Vm => self.declares(kind, project, name, &from_slice::<PutVm>(body)?),
                    Kind::NodeSettings => {
                        let put = from_slice::<PutRequest<NodeSettings>>(body)?;
                        self.declares(kind, project, name, &put)
                    }
                    Kind::FleetSettings => {
                        let put = from_slice::<PutRequest<FleetSettings>>(body)?;
                        self.declares(kind, project, name, &put)
                    }
                    Kind::Invite | Kind::Unknown => Declaration::No,
                })
            }
        }

        #[test]
        fn each_collection_writes_and_deletes_at_its_own_path() {
            // Several collections accept exactly the same delete parameters.
            $(
                let path = $resource::GET.spec.path;
                assert_eq!($resource::PUT.spec.path, path);
                assert_eq!($resource::DELETE.spec.path, path);
                assert_eq!(path.rsplit_once('/').unwrap().0, $resource::LIST.spec.path);
            )*
        }
    };
}

collections! {
    Project(ProjectSpec, NamePath, NoQuery, PutRequest): PROJECT_LIST PROJECT_GET PROJECT_PUT PROJECT_DELETE;
    User(UserSpec, NamePath, NoQuery, PutRequest): USER_LIST USER_GET USER_PUT USER_DELETE;
    Group(GroupSpec, NamePath, NoQuery, PutRequest): GROUP_LIST GROUP_GET GROUP_PUT GROUP_DELETE;
    Role(RoleSpec, NamePath, NoQuery, PutRequest): ROLE_LIST ROLE_GET ROLE_PUT ROLE_DELETE;
    AclEntry(AclSpec, NamePath, NoQuery, PutRequest): ACL_LIST ACL_GET ACL_PUT ACL_DELETE;
    Token(TokenSpec, NamePath, NoQuery, PutKey): TOKEN_LIST TOKEN_GET TOKEN_PUT TOKEN_DELETE;
    Device(DeviceSpec, NamePath, NoQuery, PutKey): DEVICE_LIST DEVICE_GET DEVICE_PUT DEVICE_DELETE;
    Grant(GrantSpec, NamePath, NoQuery, PutRequest): GRANT_LIST GRANT_GET GRANT_PUT GRANT_DELETE;
    Relay(RelaySpec, NamePath, NoQuery, PutRequest): RELAY_LIST RELAY_GET RELAY_PUT RELAY_DELETE;
    BackupKey(BackupKeySpec, NamePath, NoQuery, PutRequest): BACKUP_KEY_LIST BACKUP_KEY_GET BACKUP_KEY_PUT BACKUP_KEY_DELETE;
    Node(NodeSpec, NodePath, ProjectQuery, PutRequest): NODE_LIST NODE_GET NODE_PUT NODE_DELETE;
    StoragePool(StoragePoolSpec, PoolPath, ProjectQuery, PutRequest): STORAGE_LIST STORAGE_GET STORAGE_PUT STORAGE_DELETE;
    Image(ImageSpec, ImagePath, ProjectQuery, PutRequest): IMAGE_LIST IMAGE_GET IMAGE_PUT IMAGE_DELETE;
    Volume(VolumeSpec, VolumePath, ProjectQuery, PutRequest): VOLUME_LIST VOLUME_GET VOLUME_PUT VOLUME_DELETE;
}
