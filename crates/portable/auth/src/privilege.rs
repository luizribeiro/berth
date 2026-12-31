use std::{collections::BTreeSet, sync::LazyLock};

use roost_types::Name;

pub type PrivilegeSet = BTreeSet<Privilege>;

/// Generates [`Privilege`]. `in` has no default, so that nobody can forget to decide which built-in
/// roles hold it. Leave out those that [`BuiltinRole::includes`] adds, because they hold all that
/// another role does. After that come the [`Facts`] that are true.
///
/// `in []` is for what only a guest may do to itself, or only a node to another node. Roles that
/// somebody makes cannot contain it either.
macro_rules! privileges {
    ($($(#[$meta:meta])* $variant:ident => $key:literal
        in [$($role:ident),*] $(, $fact:ident)*;)*) => {
        roost_types::keyed_enum!(Privilege {
            $($(#[$meta])* $variant => $key,)*
        });

        impl Privilege {
            fn facts(self) -> Facts {
                match self {
                    $(Self::$variant => Facts {
                        roles: &[$(BuiltinRole::$role),*],
                        $($fact: true,)*
                        ..Facts::default()
                    },)*
                }
            }
        }
    };
}

privileges! {
    VmRead => "vm.read" in [Viewer], guest_grantable;
    VmCreate => "vm.create" in [Operator], guest_grantable, has_limits, makes_vms;
    VmConfigure => "vm.configure" in [Operator], guards_manager, has_limits, makes_vms;
    /// Let a VM run VMs of its own. Such a guest reaches parts of the host's kernel that no other does,
    /// so this is about more than its own project.
    VmNest => "vm.nest" in [Admin];
    /// Have a VM that stays until somebody deletes it. Without it, somebody can only make VMs that are
    /// deleted by themselves in the end, so what they forget does not keep its disks forever.
    VmPersist => "vm.persist" in [Operator];
    /// Who gets into a guest that exists: its user, the user's SSH keys and its user data.
    VmCredentials => "vm.credentials" in [Operator];
    VmPower => "vm.power" in [Operator], guest_grantable;
    VmConsole => "vm.console" in [Operator], guest_grantable, has_limits;
    VmExec => "vm.exec" in [Operator], guest_grantable, has_limits;
    VmProcessRead => "vm.process.read" in [Admin], has_limits;
    VmConnect => "vm.connect" in [Operator], guest_grantable, has_limits;
    VmDelete => "vm.delete" in [Operator], guest_grantable, guards_manager;
    VmUnlock => "vm.unlock" in [Admin];
    BackupRead => "backup.read" in [Viewer];
    BackupCreate => "backup.create" in [Operator];
    /// Get back what was on the disks of a VM. Takes a recovery key besides, which no node has.
    BackupRestore => "backup.restore" in [Operator];
    BackupDelete => "backup.delete" in [Admin], guards_manager;
    VolumeRead => "volume.read" in [Viewer];
    VolumeCreate => "volume.create" in [Operator], guards_manager;
    VolumeUse => "volume.use" in [Operator];
    VolumeDelete => "volume.delete" in [Operator], guards_manager;
    ImageRead => "image.read" in [Viewer, Tenant];
    ImageImport => "image.import" in [Operator], guards_manager;
    ImageUse => "image.use" in [Operator, Tenant];
    ImageDelete => "image.delete" in [Operator], guards_manager;
    StorageRead => "storage.read" in [Viewer, Tenant];
    StorageUse => "storage.use" in [Operator, Tenant];
    StorageModify => "storage.modify" in [Admin], guards_manager;
    NetworkUse => "network.use" in [Operator];
    /// Forwards that listen on more than the host's loopback address.
    NetworkExpose => "network.expose" in [Admin];
    NodeRead => "node.read" in [Viewer];
    NodeModify => "node.modify" in [Admin], guards_manager;
    NodeTarget => "node.target" in [Operator];
    ProjectRead => "project.read" in [Viewer];
    ProjectModify => "project.modify" in [Admin], guards_manager;
    FleetRead => "fleet.read" in [Viewer];
    FleetModify => "fleet.modify" in [Admin], guards_manager;
    AccessRead => "access.read" in [Viewer];
    AccessModify => "access.modify" in [Admin], guards_manager;
    GrantRead => "grant.read" in [Viewer];
    GrantModify => "grant.modify" in [Admin], guards_manager;
    GrantBind => "grant.bind" in [Admin];
    KeyRead => "key.read" in [Viewer];
    KeyManage => "key.manage" in [Admin], guards_manager;
    RelayRead => "relay.read" in [Viewer];
    RelayModify => "relay.modify" in [Admin], guards_manager;
    AuditRead => "audit.read" in [Admin];
    OperationRead => "operation.read" in [Viewer], guest_grantable;
    ManagedOverride => "managed.override" in [Admin];
    SelfRead => "self.read" in [];
    SelfWrite => "self.write" in [];
    SelfDelete => "self.delete" in [];
    NodeRpc => "node.rpc" in [];
}

/// What the declaration of a privilege says besides its name. A fact that it leaves out is false.
#[derive(Default)]
struct Facts {
    roles: &'static [BuiltinRole],
    guest_grantable: bool,
    guards_manager: bool,
    has_limits: bool,
    makes_vms: bool,
}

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
pub static GUEST_GRANTABLE: LazyLock<Vec<Privilege>> = LazyLock::new(|| {
    let all = Privilege::ALL.iter().copied();
    all.filter(|privilege| privilege.facts().guest_grantable)
        .collect()
});

impl Privilege {
    pub fn fits_a_role(self) -> bool {
        !self.facts().roles.is_empty()
    }

    /// Whether a limit of a project can be about it: what a VM is, and what goes on inside.
    pub fn has_limits(self) -> bool {
        self.facts().has_limits
    }

    /// Whether it decides how much a VM has.
    pub(crate) fn makes_vms(self) -> bool {
        self.facts().makes_vms
    }
}

/// Whether another manager than the object's own needs `managed.override`. Power, consoles and
/// commands change nothing that somebody declared, so a VM that is declared in a file can still be
/// stopped by hand. Neither can revoking a key wait for whoever declared it.
pub fn guards_manager(op: &str, privilege: Privilege) -> bool {
    privilege.facts().guards_manager && op != "key.revoke"
}

impl BuiltinRole {
    pub fn named(name: &Name) -> Option<Self> {
        name.as_str().parse().ok()
    }

    pub fn privileges(self) -> PrivilegeSet {
        let all = Privilege::ALL.iter().copied();
        all.filter(|&privilege| self.includes(privilege)).collect()
    }

    fn includes(self, privilege: Privilege) -> bool {
        privilege.facts().roles.contains(&self)
            || match self {
                Self::Admin => privilege.fits_a_role(),
                Self::Operator | Self::Converger => Self::Viewer.includes(privilege),
                Self::Viewer | Self::Tenant => false,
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
vm.persist       | admin operator                         | unguarded unlimited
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
