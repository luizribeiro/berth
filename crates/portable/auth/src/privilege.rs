use std::collections::BTreeSet;

use roost_types::Name;

pub type PrivilegeSet = BTreeSet<Privilege>;

roost_types::keyed_enum!(Privilege {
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

roost_types::keyed_enum!(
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

    /// Each privilege, all roles that hold it, and what else is so about it. Written down apart from
    /// the declaration, so that a slip there shows up as a difference. Whoever forgets that a privilege
    /// guards the manager or has limits lets somebody do more, so a line also says `unguarded` and
    /// `unlimited` where one could expect it. Sets of privileges are written in this order.
    const DESIGN: &str = "\
vm.read          | admin operator viewer converger        | grantable unlimited
vm.create        | admin operator                         | grantable unguarded limited makes-vms
vm.configure     | admin operator                         | guards-manager limited makes-vms
vm.nest          | admin                                  | unguarded unlimited
vm.credentials   | admin operator                         | unguarded unlimited
vm.power         | admin operator                         | grantable unguarded unlimited
vm.console       | admin operator                         | grantable unguarded limited
vm.exec          | admin operator                         | grantable unguarded limited
vm.process.read  | admin                                  | limited
vm.connect       | admin operator                         | grantable unguarded limited
vm.delete        | admin operator                         | grantable guards-manager unlimited
vm.unlock        | admin                                  | unguarded unlimited
backup.read      | admin operator viewer converger        |
backup.create    | admin operator                         | unguarded
backup.restore   | admin operator                         | unguarded
backup.delete    | admin                                  | guards-manager
volume.read      | admin operator viewer converger        |
volume.create    | admin operator                         | guards-manager
volume.use       | admin operator                         | unguarded
volume.delete    | admin operator                         | guards-manager
image.read       | admin operator viewer tenant converger |
image.import     | admin operator                         | guards-manager
image.use        | admin operator tenant                  | unguarded
image.delete     | admin operator                         | guards-manager
storage.read     | admin operator viewer tenant converger |
storage.use      | admin operator tenant                  | unguarded
storage.modify   | admin                                  | guards-manager
network.use      | admin operator                         | unguarded
network.expose   | admin                                  | unguarded
node.read        | admin operator viewer converger        |
node.modify      | admin                                  | guards-manager
node.target      | admin operator                         | unguarded
project.read     | admin operator viewer converger        |
project.modify   | admin                                  | guards-manager
fleet.read       | admin operator viewer converger        |
fleet.modify     | admin                                  | guards-manager
access.read      | admin operator viewer converger        |
access.modify    | admin                                  | guards-manager
grant.read       | admin operator viewer converger        |
grant.modify     | admin                                  | guards-manager
grant.bind       | admin                                  | unguarded
key.read         | admin operator viewer converger        |
key.manage       | admin                                  | guards-manager
relay.read       | admin operator viewer converger        |
relay.modify     | admin                                  | guards-manager
audit.read       | admin                                  |
operation.read   | admin operator viewer converger        | grantable
managed.override | admin                                  | unguarded
self.read        |                                        |
self.write       |                                        |
self.delete      |                                        |
node.rpc         |                                        |
";

    #[test]
    fn every_privilege_is_what_the_design_says() {
        let words = |facts: &mut dyn Iterator<Item = (&'static str, bool)>| {
            let so = facts.filter_map(|(word, is_so)| is_so.then_some(word));
            so.collect::<Vec<_>>().join(" ")
        };
        for (&privilege, row) in Privilege::ALL.iter().zip(DESIGN.lines()) {
            let mut roles = (BuiltinRole::ALL.iter())
                .map(|role| (role.key(), role.privileges().contains(&privilege)));
            let key = privilege.key();
            let guards = guards_manager("any.other", privilege);
            let changes = privilege.fits_a_role() && !key.ends_with(".read");
            let limited = privilege.has_limits();
            let mut facts = [
                ("grantable", GUEST_GRANTABLE.contains(&privilege)),
                ("guards-manager", guards),
                ("unguarded", changes && !guards),
                ("limited", limited),
                ("unlimited", key.starts_with("vm.") && !limited),
                ("makes-vms", privilege.makes_vms()),
            ]
            .into_iter();
            let (roles, facts) = (words(&mut roles), words(&mut facts));
            let design: Vec<_> = row.split('|').map(str::trim).collect();
            assert_eq!([key, &roles, &facts], *design);
            assert_eq!(
                format!("{privilege:?}").to_lowercase(),
                key.replace('.', "")
            );
            assert_eq!(privilege.fits_a_role(), !roles.is_empty(), "{row}");
            assert!(limited || !privilege.makes_vms(), "{row}");
            assert!(!guards_manager("key.revoke", privilege), "{row}");
        }
        assert_eq!(Privilege::ALL.len(), DESIGN.lines().count());
        assert!(GUEST_GRANTABLE.is_sorted_by(|one, next| one < next));
    }

    #[test]
    fn viewers_only_read_and_never_the_audit_log() {
        for role in [BuiltinRole::Viewer, BuiltinRole::Converger] {
            assert!(role.privileges().iter().all(|p| p.key().ends_with(".read")));
            assert!(!role.privileges().contains(&Privilege::AuditRead));
        }
    }

    #[test]
    fn tenants_and_grants_have_nothing_that_operators_lack() {
        let operator = BuiltinRole::Operator.privileges();
        assert!(BuiltinRole::Tenant.privileges().is_subset(&operator));
        assert!(GUEST_GRANTABLE.iter().all(|p| operator.contains(p)));
    }
}
