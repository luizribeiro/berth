use std::collections::BTreeSet;

use berth_types::Name;

pub type PrivilegeSet = BTreeSet<Privilege>;

berth_types::keyed_enum!(Privilege {
    VmRead => "vm.read",
    VmCreate => "vm.create",
    VmConfigure => "vm.configure",
    /// Let a VM run VMs of its own. Such a guest reaches parts of the host's kernel that no other does,
    /// so this is about more than its own project.
    VmNest => "vm.nest",
    /// Who gets into a guest that exists: its user, the user's SSH keys and its user data.
    VmCredentials => "vm.credentials",
    VmPower => "vm.power",
    VmConsole => "vm.console",
    VmExec => "vm.exec",
    VmProcessRead => "vm.process.read",
    VmConnect => "vm.connect",
    VmDelete => "vm.delete",
    VmUnlock => "vm.unlock",
    BackupRead => "backup.read",
    BackupCreate => "backup.create",
    /// Get back what was on the disks of a VM. Takes a recovery key besides, which no node has.
    BackupRestore => "backup.restore",
    BackupDelete => "backup.delete",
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
    /// Forwards that listen on more than the host's loopback address.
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

berth_types::keyed_enum!(
    /// Roles that exist in every fleet and cannot be edited, deleted or shadowed.
    BuiltinRole {
        Admin => "admin",
        Operator => "operator",
        Viewer => "viewer",
        /// For somebody with a project: what VMs are made of and is in no project.
        Tenant => "tenant",
        /// Held by the service that applies declared resources.
        Converger => "converger",
    }
);

/// All that a grant can give to a guest.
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

/// What only a guest may do to itself, or only a node to another node. No role contains these.
const NEVER_IN_A_ROLE: [Privilege; 4] = [
    Privilege::SelfRead,
    Privilege::SelfWrite,
    Privilege::SelfDelete,
    Privilege::NodeRpc,
];

impl Privilege {
    pub fn fits_a_role(self) -> bool {
        !NEVER_IN_A_ROLE.contains(&self)
    }

    /// Whether a limit of a project can be about it: what a VM is, and what goes on inside.
    pub fn has_limits(self) -> bool {
        matches!(
            self,
            Self::VmCreate
                | Self::VmConfigure
                | Self::VmExec
                | Self::VmProcessRead
                | Self::VmConnect
                | Self::VmConsole
        )
    }

    /// Whether it decides how much a VM has.
    pub(crate) fn makes_vms(self) -> bool {
        matches!(self, Self::VmCreate | Self::VmConfigure)
    }
}

/// Whether another manager than the object's own needs `managed.override`. Power, consoles and
/// commands change nothing that somebody declared, so a VM that is declared in a file can still be
/// stopped by hand. Neither can revoking a key wait for whoever declared it.
pub fn guards_manager(op: &str, privilege: Privilege) -> bool {
    use Privilege as P;
    let changes_objects = matches!(
        privilege,
        P::VmConfigure
            | P::VmDelete
            | P::BackupDelete
            | P::VolumeCreate
            | P::VolumeDelete
            | P::ImageImport
            | P::ImageDelete
            | P::StorageModify
            | P::NodeModify
            | P::ProjectModify
            | P::FleetModify
            | P::AccessModify
            | P::GrantModify
            | P::KeyManage
            | P::RelayModify
    );
    changes_objects && op != "key.revoke"
}

impl BuiltinRole {
    pub fn named(name: &Name) -> Option<Self> {
        name.as_str().parse().ok()
    }

    pub fn privileges(self) -> PrivilegeSet {
        Privilege::ALL
            .iter()
            .copied()
            .filter(|&privilege| privilege.fits_a_role() && self.includes(privilege))
            .collect()
    }

    fn includes(self, privilege: Privilege) -> bool {
        use Privilege as P;
        match self {
            Self::Admin => true,
            Self::Viewer | Self::Converger => matches!(
                privilege,
                P::VmRead
                    | P::BackupRead
                    | P::VolumeRead
                    | P::ImageRead
                    | P::StorageRead
                    | P::NodeRead
                    | P::ProjectRead
                    | P::FleetRead
                    | P::AccessRead
                    | P::GrantRead
                    | P::KeyRead
                    | P::RelayRead
                    | P::OperationRead
            ),
            Self::Tenant => matches!(
                privilege,
                P::ImageRead | P::ImageUse | P::StorageRead | P::StorageUse
            ),
            Self::Operator => {
                Self::Viewer.includes(privilege)
                    || matches!(
                        privilege,
                        P::VmCreate
                            | P::VmConfigure
                            | P::VmCredentials
                            | P::VmPower
                            | P::VmConsole
                            | P::VmExec
                            | P::VmConnect
                            | P::VmDelete
                            | P::BackupCreate
                            | P::BackupRestore
                            | P::VolumeCreate
                            | P::VolumeUse
                            | P::VolumeDelete
                            | P::ImageImport
                            | P::ImageUse
                            | P::ImageDelete
                            | P::StorageUse
                            | P::NetworkUse
                            | P::NodeTarget
                    )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new privilege must be put into the right roles on purpose.
    #[test]
    fn builtin_roles_hold_exactly_what_the_design_says() {
        let missing_from = |role: BuiltinRole| {
            let held = role.privileges();
            Privilege::ALL
                .iter()
                .filter(|privilege| !held.contains(privilege))
                .map(|privilege| privilege.key())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            missing_from(BuiltinRole::Admin),
            ["self.read", "self.write", "self.delete", "node.rpc"]
        );
        assert_eq!(
            missing_from(BuiltinRole::Operator),
            [
                "vm.nest",
                "vm.process.read",
                "vm.unlock",
                "backup.delete",
                "storage.modify",
                "network.expose",
                "node.modify",
                "project.modify",
                "fleet.modify",
                "access.modify",
                "grant.modify",
                "grant.bind",
                "key.manage",
                "relay.modify",
                "audit.read",
                "managed.override",
                "self.read",
                "self.write",
                "self.delete",
                "node.rpc",
            ]
        );
        for role in [BuiltinRole::Viewer, BuiltinRole::Converger] {
            assert!(role.privileges().iter().all(|p| p.key().ends_with(".read")));
            assert!(!role.privileges().contains(&Privilege::AuditRead));
            assert_eq!(role.privileges().len(), 13);
        }
        let tenant = BuiltinRole::Tenant.privileges();
        assert_eq!(
            tenant.iter().map(|p| p.key()).collect::<Vec<_>>(),
            ["image.read", "image.use", "storage.read", "storage.use"]
        );
        assert!(tenant.is_subset(&BuiltinRole::Operator.privileges()));
    }

    #[test]
    fn grants_give_nothing_that_operators_lack() {
        let operator = BuiltinRole::Operator.privileges();
        assert!(GUEST_GRANTABLE.iter().all(|p| operator.contains(p)));
    }
}
