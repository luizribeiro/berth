use std::collections::BTreeSet;

use berth_api::{
    AuthKind, ImagePath, Method, OPS, OpScope, OpSpec, PayloadKind, VmPath, find, ops,
};
use berth_auth::{GuestExposure, Privilege, TargetKind};
use schemars::SchemaGenerator;
use serde_json::Value;

fn placeholders(path: &str) -> Vec<&str> {
    path.split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
        .collect()
}

fn exposed(exposure: GuestExposure) -> BTreeSet<&'static str> {
    OPS.iter()
        .filter(|op| op.guest == exposure)
        .map(|op| op.id)
        .collect()
}

#[test]
fn ids_and_routes_are_unique() {
    let ids: BTreeSet<_> = OPS.iter().map(|op| op.id).collect();
    assert_eq!(ids.len(), OPS.len());
    let routes: BTreeSet<_> = OPS.iter().map(|op| (op.method, op.path)).collect();
    assert_eq!(routes.len(), OPS.len());
}

#[test]
fn path_templates_match_their_parameters() {
    for op in OPS {
        assert_eq!(placeholders(op.path), op.path_params, "{op:?}");
        assert!(op.path.starts_with("/v1/"), "{op:?}");
    }
}

#[test]
fn paths_are_filled_from_typed_parameters() {
    let vm = VmPath {
        vm: "web".parse().unwrap(),
    };
    assert_eq!(ops::VM_CONSOLE.path(&vm), "/v1/vms/web/console");
    let image = ImagePath {
        image: "debian-13".parse().unwrap(),
    };
    assert_eq!(
        ops::IMAGE_IMPORT.path(&image),
        "/v1/images/debian-13/content"
    );
}

#[test]
fn only_these_operations_skip_the_privilege_check() {
    let open: BTreeSet<_> = OPS
        .iter()
        .filter(|op| op.privilege.is_none())
        .map(|op| op.id)
        .collect();
    assert_eq!(
        open,
        [
            "access.effective",
            "invite.accept",
            "openapi.get",
            "roster.append",
            "version.get",
            "whoami.get",
        ]
        .into()
    );
    let public: BTreeSet<_> = OPS
        .iter()
        .filter(|op| op.auth == AuthKind::Public)
        .map(|op| op.id)
        .collect();
    assert_eq!(public, ["openapi.get", "version.get"].into());
}

#[test]
fn guests_reach_exactly_these_operations() {
    assert_eq!(
        exposed(GuestExposure::SelfOnly),
        [
            "self.delete",
            "self.get",
            "self.metadata",
            "self.quota",
            "self.ready",
            "version.get",
            "whoami.get",
        ]
        .into()
    );
    assert_eq!(
        exposed(GuestExposure::Granted),
        [
            "operation.get",
            "operation.list",
            "placement.plan",
            "vm.connect",
            "vm.console",
            "vm.create",
            "vm.delete",
            "vm.exec",
            "vm.get",
            "vm.list",
            "vm.locate",
            "vm.log",
            "vm.reset",
            "vm.pause",
            "vm.resume",
            "vm.restart",
            "vm.start",
            "vm.stop",
        ]
        .into()
    );
}

/// `authorize` gives a node nothing but `node.rpc`, and nobody else has it.
#[test]
fn node_rpc_is_for_nodes_and_nodes_have_nothing_else() {
    for op in OPS {
        let internal = op.path.starts_with("/v1/node/") || op.id == "image.content";
        assert_eq!(op.node_only, internal, "{op:?}");
        assert_eq!(op.privilege == Some(Privilege::NodeRpc), internal, "{op:?}");
        if internal {
            assert_eq!(op.guest, GuestExposure::Never, "{op:?}");
            assert_eq!(op.auth, AuthKind::Principal, "{op:?}");
        }
    }
}

/// Labels, pools and explicit-only decide who controls a node, so whoever may tune one node must
/// not be able to set them.
#[test]
fn changing_the_fleets_view_of_a_node_takes_a_fleet_administrator() {
    for id in ["node.put", "node.delete"] {
        let op = find(id).unwrap();
        assert_eq!(op.privilege, Some(Privilege::FleetModify), "{op:?}");
        assert_eq!(op.scope, OpScope::Home, "{op:?}");
    }
    // They have the limits of every project, so whoever runs one could lift its own.
    let settings = find("fleet.settings.put").unwrap();
    assert_eq!(settings.privilege, Some(Privilege::FleetModify));
    assert_eq!(settings.scope, OpScope::Home);
    let settings = find("node.settings.put").unwrap();
    assert_eq!(settings.privilege, Some(Privilege::NodeModify));
}

#[test]
fn removals_signed_by_an_authority_are_taken_by_any_node() {
    let append = find("roster.append").unwrap();
    assert_eq!(append.auth, AuthKind::Authority);
    assert_eq!(append.scope, OpScope::Local);
}

/// Policy, membership and grants have one writer. Everything else of theirs is read anywhere.
#[test]
fn only_the_home_node_writes_what_the_fleet_shares() {
    let shared = [
        TargetKind::Project,
        TargetKind::Access,
        TargetKind::Grant,
        TargetKind::Key,
        TargetKind::Relay,
    ];
    for op in OPS.iter().filter(|op| shared.contains(&op.target)) {
        let expected = match op.method {
            // A node may have something to add, and only it knows its file.
            Method::Get if op.id == "settings.show" => OpScope::Host,
            Method::Get => OpScope::Local,
            _ => OpScope::Home,
        };
        assert_eq!(op.scope, expected, "{op:?}");
    }
}

#[test]
fn a_spec_is_checked_for_everything_it_names() {
    for id in ["vm.create", "vm.put", "vm.patch", "placement.plan"] {
        let op = find(id).unwrap();
        for privilege in [
            Privilege::ImageUse,
            Privilege::VolumeUse,
            Privilege::StorageUse,
            Privilege::NetworkUse,
            Privilege::NetworkExpose,
            Privilege::VmNest,
            Privilege::NodeTarget,
        ] {
            assert!(op.uses.contains(&privilege), "{op:?} {privilege}");
        }
    }
}

#[test]
fn a_change_that_shows_an_object_takes_the_right_to_read_it() {
    let reads: Vec<_> = (OPS.iter())
        .filter_map(|op| Some(format!("{} {}", op.id, op.reads()?)))
        .collect();
    assert_eq!(
        reads,
        [
            "vm.put vm.read",
            "vm.patch vm.read",
            "vm.unlock vm.read",
            "vm.rename vm.read",
            "image.put image.read",
            "image.import image.read",
            "image.convert image.read",
            "volume.put volume.read",
            "storage.put storage.read",
            "node.put node.read",
            "node.settings.put node.read",
            "project.put project.read",
            "user.put access.read",
            "group.put access.read",
            "role.put access.read",
            "acl.put access.read",
            "grant.put grant.read",
            "token.put key.read",
            "device.put key.read",
            "relay.put relay.read",
            "fleet.settings.put fleet.read",
            "backup.key.put fleet.read",
        ]
    );
    for op in OPS.iter().filter(|op| op.method == Method::Put) {
        assert!(op.reads().is_some(), "{op:?}");
    }
}

/// Every type of answer says for itself whether it has an object, which is easy to forget.
#[test]
fn an_answer_with_an_object_says_so() {
    let mut silent = BTreeSet::new();
    for op in OPS.iter().filter(|op| op.method != Method::Get) {
        let mut generator = SchemaGenerator::default();
        let Some(reply) = (op.response_schema)(&mut generator).map(Value::from) else {
            continue;
        };
        let has = |schema: &Value, field| schema["properties"].get(field).is_some();
        let schemas = generator.take_definitions(true);
        let has_object = (schemas.values().chain([&reply]))
            .any(|schema| has(schema, "metadata") && has(schema, "spec"));
        assert!(has_object || !op.shows_object, "{op:?}");
        if has_object && !op.shows_object {
            silent.insert(reply["$ref"].as_str().unwrap_or_default().to_owned());
        }
    }
    // Whoever makes a VM hears only what he asked for.
    assert_eq!(silent, ["#/$defs/VmCreated".to_owned()].into());
}

#[test]
fn a_users_own_devices_can_be_invited_without_running_the_fleet() {
    for id in ["invite.list", "invite.create", "invite.delete"] {
        let op = find(id).unwrap();
        let privilege = |target| op.privilege_for(target);
        assert_eq!(privilege(TargetKind::Fleet), Some(Privilege::FleetModify));
        assert_eq!(privilege(TargetKind::Key), Some(Privilege::KeyManage));
        assert_eq!(privilege(TargetKind::Vm), None);
    }
}

#[test]
fn managed_objects_are_guarded_against_writes_but_not_against_verbs() {
    let guards = |id: &str| find(id).unwrap().guards_manager();
    for id in [
        "vm.put",
        "vm.patch",
        "vm.delete",
        "role.put",
        "image.import",
    ] {
        assert!(guards(id), "{id}");
    }
    for id in [
        "vm.stop",
        "vm.start",
        "vm.get",
        "vm.create",
        "self.delete",
        "vm.console",
        "key.revoke",
        "invite.list",
    ] {
        assert!(!guards(id), "{id}");
    }
    for op in OPS {
        let writes = matches!(op.method, Method::Put | Method::Patch | Method::Delete);
        if writes && op.privilege != Some(Privilege::SelfDelete) {
            assert!(op.guards_manager(), "{op:?}");
        }
    }
}

#[test]
fn replies_agree_with_methods_and_status() {
    let is = |op: &OpSpec, kind| op.reply == kind;
    for op in OPS {
        assert_eq!(op.success == 101, is(op, PayloadKind::Upgrade), "{op:?}");
        assert_eq!(op.success == 204, is(op, PayloadKind::Empty), "{op:?}");
        if matches!(op.method, Method::Get | Method::Delete) {
            assert_eq!(op.body, PayloadKind::Empty, "{op:?}");
        }
        if op.scope == OpScope::Fanout {
            assert_eq!(op.method, Method::Get, "{op:?}");
        }
    }
}

#[test]
fn every_kind_the_manifest_declares_can_be_written() {
    for id in [
        "project",
        "user",
        "group",
        "role",
        "acl",
        "token",
        "device",
        "relay",
        "node",
        "grant",
        "node.settings",
        "storage",
        "image",
        "volume",
        "vm",
    ] {
        let op = find(&format!("{id}.put")).unwrap_or_else(|| panic!("{id} has no put"));
        assert_eq!(op.method, Method::Put);
    }
    assert!(find("web.get").is_none());
}

#[test]
fn snapshot_changes_are_versioned_and_require_access_to_credentials() {
    for op in [
        ops::VM_SNAPSHOT_CREATE.spec,
        ops::VM_SNAPSHOT_RESTORE.spec,
        ops::VM_SNAPSHOT_DELETE.spec,
    ] {
        assert_eq!(op.target, TargetKind::Vm);
        assert_eq!(op.guest, GuestExposure::Never);
        assert!(op.takes_version());
        assert!(op.uses.contains(&Privilege::VmCredentials));
    }
    for op in [ops::VM_SNAPSHOT_CREATE.spec, ops::VM_SNAPSHOT_RESTORE.spec] {
        assert!(op.uses.contains(&Privilege::StorageUse));
    }
    assert!(
        ops::VM_SNAPSHOT_RESTORE
            .spec
            .uses
            .contains(&Privilege::VmPower)
    );
    assert!(
        ops::VM_SNAPSHOT_RESTORE
            .spec
            .uses
            .contains(&Privilege::VmConfigure)
    );
    assert!(!ops::VM_SNAPSHOT_LIST.spec.takes_version());
}
