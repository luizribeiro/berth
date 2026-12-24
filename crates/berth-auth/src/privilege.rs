use std::collections::BTreeSet;

pub type PrivilegeSet = BTreeSet<Privilege>;

berth_types::keyed_enum!(Privilege {
    VmRead => "vm.read",
    VmCreate => "vm.create",
    VmConfigure => "vm.configure",
    VmPower => "vm.power",
    VmConsole => "vm.console",
    VmExec => "vm.exec",
    VmConnect => "vm.connect",
    VmDelete => "vm.delete",
    VmUnlock => "vm.unlock",
    VolumeRead => "volume.read",
    VolumeCreate => "volume.create",
    VolumeUse => "volume.use",
    VolumeDelete => "volume.delete",
    ImageRead => "image.read",
    ImageImport => "image.import",
    ImageUse => "image.use",
    ImageDelete => "image.delete",
    StorageRead => "storage.read",
    StorageUse => "storage.use",
    StorageModify => "storage.modify",
    NetworkUse => "network.use",
    /// Forward ports of the host that are not on its loopback address.
    NetworkExpose => "network.expose",
    NodeRead => "node.read",
    NodeModify => "node.modify",
    NodeTarget => "node.target",
    ProjectRead => "project.read",
    ProjectModify => "project.modify",
    FleetRead => "fleet.read",
    FleetModify => "fleet.modify",
    AccessRead => "access.read",
    AccessModify => "access.modify",
    GrantRead => "grant.read",
    GrantModify => "grant.modify",
    GrantBind => "grant.bind",
    KeyRead => "key.read",
    KeyManage => "key.manage",
    RelayRead => "relay.read",
    RelayModify => "relay.modify",
    AuditRead => "audit.read",
    OperationRead => "operation.read",
    ManagedOverride => "managed.override",
    SelfRead => "self.read",
    SelfWrite => "self.write",
    SelfDelete => "self.delete",
    NodeRpc => "node.rpc",
});

/// All that a grant may give to a guest.
pub const GUEST_GRANTABLE: &[Privilege] = &[
    Privilege::VmRead,
    Privilege::VmCreate,
    Privilege::VmPower,
    Privilege::VmConsole,
    Privilege::VmExec,
    Privilege::VmConnect,
    Privilege::VmDelete,
    Privilege::OperationRead,
];

berth_types::keyed_enum!(
    /// Roles that exist in every fleet and cannot be edited, deleted or shadowed.
    BuiltinRole {
        Admin => "admin",
        Operator => "operator",
        Viewer => "viewer",
        /// Held by the service that applies declared resources.
        Converger => "converger",
    }
);

impl BuiltinRole {
    pub fn privileges(self) -> PrivilegeSet {
        todo!()
    }
}
