use std::collections::{BTreeMap, BTreeSet};

use roost_api::{
    AuthKind, COLLECTIONS, ImagePath, InManifest, Manifest, Method, OPS, OpScope, OpSpec,
    PayloadKind, VmPath, find, ops,
};
use roost_auth::{GuestExposure, Privilege, TargetKind};
use schemars::{SchemaGenerator, schema_for};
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

/// The operations with an id that an earlier one has.
fn repeated(ops: &[&OpSpec]) -> Vec<&'static str> {
    let mut ids = BTreeSet::new();
    let ids = ops.iter().map(|op| op.id).filter(|id| !ids.insert(*id));
    ids.collect()
}

/// Every two operations that some path fits both of.
fn overlapping(ops: &[&OpSpec]) -> Vec<[&'static str; 2]> {
    let is_open = |segment: &str| segment.starts_with('{');
    let fit_one_path = |a: &OpSpec, b: &OpSpec| {
        let [a, b] = [a, b].map(|op| op.path.split('/').collect::<Vec<_>>());
        let mut segments = a.iter().zip(&b);
        a.len() == b.len() && segments.all(|(a, b)| a == b || is_open(a) || is_open(b))
    };
    let mut overlapping = Vec::new();
    for (at, op) in ops.iter().enumerate() {
        for other in &ops[at + 1..] {
            if op.method == other.method && fit_one_path(op, other) {
                overlapping.push([op.id, other.id]);
            }
        }
    }
    overlapping
}

#[test]
fn ids_are_unique() {
    assert_eq!(repeated(&OPS), [""; 0]);
    let vm = ops::VM_CONSOLE.spec;
    let elsewhere = OpSpec {
        path: "/v1/console",
        ..*vm
    };
    assert_eq!(repeated(&[vm, &elsewhere]), ["vm.console"]);
}

/// The router takes the first that fits, so the order of the declarations would decide otherwise.
#[test]
fn no_path_fits_two_operations() {
    assert_eq!(overlapping(&OPS), [[""; 2]; 0]);
    let vm = ops::VM_CONSOLE.spec;
    for path in [vm.path, "/v1/vms/{vm}/{view}"] {
        let renamed = OpSpec {
            id: "vm.screen",
            path,
            ..*vm
        };
        assert_eq!(overlapping(&[vm, &renamed]), [["vm.console", "vm.screen"]]);
    }
}

#[test]
fn path_templates_match_their_parameters() {
    for op in OPS.iter() {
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

/// They say to which fleet a node belongs, which nobody from outside may, whatever their role.
#[test]
fn only_an_administrator_of_the_node_claims_a_fleet_or_joins_one() {
    let local = OPS.iter().filter(|op| op.auth == AuthKind::LocalAdmin);
    let local: BTreeSet<_> = local.map(|op| op.id).collect();
    assert_eq!(local, ["fleet.claim", "fleet.join"].into());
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
    for op in OPS.iter() {
        let internal = op.path.starts_with("/v1/node/") || op.id == "image.content";
        assert_eq!(op.auth == AuthKind::Node, internal, "{op:?}");
        assert_eq!(op.privilege == Some(Privilege::NodeRpc), internal, "{op:?}");
        if internal {
            assert_eq!(op.guest, GuestExposure::Never, "{op:?}");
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

/// An invite lets in one device or node, and only the home node knows whether it did.
#[test]
fn everything_about_invites_happens_on_the_home_node() {
    for id in [
        "invite.list",
        "invite.create",
        "invite.delete",
        "invite.accept",
    ] {
        assert_eq!(find(id).unwrap().scope, OpScope::Home, "{id}");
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
            Privilege::VmPersist,
            Privilege::NodeTarget,
        ] {
            assert!(op.uses().contains(&privilege), "{op:?} {privilege}");
        }
    }
}

/// What it takes to look at the objects of each collection, to write one and to delete one.
const COLLECTED: &[(&str, Privilege, Privilege, Privilege)] = {
    use Privilege::*;
    &[
        ("acl", AccessRead, AccessModify, AccessModify),
        ("backupKeys", FleetRead, FleetModify, FleetModify),
        ("devices", KeyRead, KeyManage, KeyManage),
        ("grants", GrantRead, GrantModify, GrantModify),
        ("groups", AccessRead, AccessModify, AccessModify),
        ("images", ImageRead, ImageImport, ImageDelete),
        ("nodes", NodeRead, FleetModify, FleetModify),
        ("projects", ProjectRead, ProjectModify, ProjectModify),
        ("relays", RelayRead, RelayModify, RelayModify),
        ("roles", AccessRead, AccessModify, AccessModify),
        ("storagePools", StorageRead, StorageModify, StorageModify),
        ("tokens", KeyRead, KeyManage, KeyManage),
        ("users", AccessRead, AccessModify, AccessModify),
        ("volumes", VolumeRead, VolumeCreate, VolumeDelete),
    ]
};

/// A list shows as much of each object as a look at it does, so both take the same right.
#[test]
fn a_collection_is_read_written_and_deleted_with_its_own_rights() {
    let there: BTreeSet<_> = COLLECTIONS.iter().map(|found| found.property).collect();
    let said: BTreeSet<_> = COLLECTED.iter().map(|(property, ..)| *property).collect();
    assert_eq!(there, said, "`COLLECTED` has the rights of each collection");
    for &(property, read, write, delete) in COLLECTED {
        let found = COLLECTIONS.iter().find(|found| found.property == property);
        let found = found.unwrap();
        let ops = [found.list, found.get, found.put, found.delete];
        let rights = [read, read, write, delete].map(Some);
        assert_eq!(ops.map(|op| op.privilege), rights, "{property}");
    }
}

/// Devices logged in and nodes joined, so they are there without an entry.
#[test]
fn a_missing_line_deletes_everything_but_devices_and_nodes() {
    let mut kept = BTreeSet::new();
    for found in COLLECTIONS.iter() {
        let declared = InManifest::Under(found.property);
        assert_eq!(found.put.manifest, declared, "{:?}", found.put);
        if let InManifest::Never(_) = found.delete.manifest {
            kept.insert(found.property);
        } else {
            assert_eq!(found.delete.manifest, declared, "{:?}", found.delete);
        }
        // The daemon looks for the object of either, whatever a manifest does with it.
        for op in [found.put, found.delete] {
            assert_eq!(op.manifest_kind(), Some(found.kind), "{op:?}");
        }
    }
    assert_eq!(kept, ["devices", "nodes"].into());
    let enrolled = COLLECTIONS.iter().filter(|found| found.enrolled);
    assert_eq!(kept, enrolled.map(|found| found.property).collect());

    // A manifest that wants a key or a node gone for good has to name it.
    let named = [ops::KEY_REVOKE.spec, ops::ROSTER_APPEND.spec].map(|op| op.manifest);
    let expected = ["revokedKeys", "signedChanges"].map(InManifest::Under);
    assert_eq!(named, expected);
}

/// What each operation takes that belongs to no collection.
const NEEDED: &[(Privilege, &str)] = {
    use Privilege::*;
    &[
        (VmRead, "vm.list vm.get vm.locate vm.clone vm.snapshot.list"),
        (VmRead, "telemetry.list event.watch"),
        (VmCreate, "vm.create placement.plan"),
        (VmConfigure, "vm.put vm.patch vm.rename"),
        (VmConfigure, "vm.move vm.snapshot.delete"),
        (VmPower, "vm.start vm.stop vm.restart"),
        (VmPower, "vm.reset vm.pause vm.resume"),
        // What a guest writes there can be a secret, as much as what somebody types.
        (VmConsole, "vm.console vm.log"),
        (VmExec, "vm.exec"),
        (VmProcessRead, "vm.processes"),
        (VmConnect, "vm.connect"),
        (VmDelete, "vm.delete"),
        (VmUnlock, "vm.unlock"),
        (BackupRead, "backup.list"),
        (BackupCreate, "vm.backup vm.snapshot.create"),
        (BackupRestore, "backup.open backup.restore"),
        (BackupRestore, "vm.restore vm.snapshot.restore"),
        (BackupDelete, "backup.delete"),
        (ImageRead, "image.export"),
        (ImageImport, "image.import image.convert"),
        (NodeRead, "node.settings.get"),
        (NodeModify, "node.settings.put node.system fleet.join"),
        (ProjectRead, "settings.show"),
        (FleetRead, "fleet.get fleet.settings.get roster.get"),
        (FleetModify, "fleet.claim fleet.settings.put"),
        // For the device of a user it is `KeyManage`, see the test about that.
        (FleetModify, "invite.list invite.create invite.delete"),
        (KeyManage, "key.revoke"),
        (AuditRead, "audit.list"),
        (OperationRead, "operation.list operation.get"),
        (SelfRead, "self.get self.metadata self.quota"),
        (SelfWrite, "self.ready"),
        (SelfDelete, "self.delete"),
        (NodeRpc, "image.content noderpc.roster noderpc.advert"),
        (NodeRpc, "noderpc.commit noderpc.locate noderpc.created"),
        (NodeRpc, "noderpc.move noderpc.project noderpc.outcome"),
        (NodeRpc, "noderpc.lease noderpc.unlease noderpc.quote"),
        (NodeRpc, "noderpc.reserve noderpc.settle noderpc.release"),
    ]
};

/// Most rights belong to a role together with others, so whoever has the role notices no difference
/// when an operation asks for another one of these.
#[test]
fn whoever_does_this_needs_exactly_this_right() {
    let mut unsaid: BTreeMap<_, _> = (OPS.iter())
        .filter_map(|op| Some((op.id, op.privilege?)))
        .collect();
    for found in COLLECTIONS.iter() {
        for op in [found.list, found.get, found.put, found.delete] {
            unsaid.remove(op.id);
        }
    }
    for &(right, ids) in NEEDED {
        for id in ids.split(' ') {
            assert_eq!(unsaid.remove(id), Some(right), "{id}");
        }
    }
    assert!(
        unsaid.is_empty(),
        "say in `NEEDED` which right these take, or in `COLLECTED` if they belong to a collection: \
         {unsaid:?}"
    );
}

#[test]
fn a_change_that_shows_an_object_takes_the_right_to_read_it() {
    for found in COLLECTIONS.iter() {
        assert_eq!(found.put.reads(), found.get.privilege, "{:?}", found.put);
    }
    let is_collected = |op: &OpSpec| COLLECTIONS.iter().any(|found| found.put.id == op.id);
    let reads: BTreeSet<_> = (OPS.iter().filter(|op| !is_collected(op)))
        .filter_map(|op| Some(format!("{} {}", op.id, op.reads()?)))
        .collect();
    let expected: BTreeSet<_> = [
        "vm.put vm.read",
        "vm.patch vm.read",
        "vm.unlock vm.read",
        "vm.rename vm.read",
        "image.import image.read",
        "image.convert image.read",
        "node.settings.put node.read",
        "fleet.settings.put fleet.read",
    ]
    .map(str::to_owned)
    .into();
    assert_eq!(reads, expected);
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
    for op in OPS.iter() {
        let writes = matches!(op.method, Method::Put | Method::Patch | Method::Delete);
        if writes && op.privilege != Some(Privilege::SelfDelete) {
            assert!(op.guards_manager(), "{op:?}");
        }
    }
}

#[test]
fn replies_agree_with_methods_and_status() {
    let is = |op: &OpSpec, kind| op.reply == kind;
    for op in OPS.iter() {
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

/// Whatever a caller can put in a request, a manifest can say too.
#[test]
fn an_entry_has_every_field_of_the_request() {
    fn properties(schema: &Value) -> BTreeSet<String> {
        let properties = schema["properties"].as_object().unwrap();
        properties.keys().cloned().collect()
    }
    fn resolve<'a>(schema: &'a Value, defs: &'a Value) -> &'a Value {
        match schema["$ref"].as_str() {
            Some(target) => &defs[target.rsplit('/').next().unwrap()],
            None => schema,
        }
    }

    let manifest = schema_for!(Manifest);
    let manifest = manifest.as_value();
    for op in OPS.iter().filter(|op| op.method == Method::Put) {
        let InManifest::Under(property) = op.manifest else {
            continue;
        };
        let mut generator = SchemaGenerator::default();
        let request = (op.request_schema)(&mut generator).unwrap();
        let defs = Value::Object(generator.take_definitions(true));
        let request = resolve(request.as_value(), &defs);

        let kind = &manifest["properties"][property];
        let entry = match kind["patternProperties"].as_object() {
            Some(entries) => entries.values().next().unwrap(),
            // The settings of a fleet or a node are one object, without labels.
            None => {
                let settings = &request["properties"]["spec"]["$ref"];
                assert_eq!(kind["anyOf"][0]["$ref"], *settings, "{property}");
                continue;
            }
        };
        let entry = resolve(entry, &manifest["$defs"]);
        let mut fields = properties(request);
        if property == "images" {
            // Its spec is not known before the image is.
            fields.remove("spec");
            fields.extend(properties(resolve(&request["properties"]["spec"], &defs)));
            assert!(fields.remove("url"));
            fields.insert("source".into());
        } else {
            let spec = |object: &Value| object["properties"]["spec"]["$ref"].clone();
            assert!(spec(request).is_string(), "{property}");
            assert_eq!(spec(entry), spec(request), "{property}");
        }
        let missing: Vec<_> = fields.difference(&properties(entry)).cloned().collect();
        assert!(missing.is_empty(), "{property} lacks {missing:?}");
    }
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
        assert!(op.uses().contains(&Privilege::VmCredentials));
    }
    for op in [ops::VM_SNAPSHOT_CREATE.spec, ops::VM_SNAPSHOT_RESTORE.spec] {
        assert!(op.uses().contains(&Privilege::StorageUse));
    }
    assert!(
        ops::VM_SNAPSHOT_RESTORE
            .spec
            .uses()
            .contains(&Privilege::VmPower)
    );
    assert!(
        ops::VM_SNAPSHOT_RESTORE
            .spec
            .uses()
            .contains(&Privilege::VmConfigure)
    );
    assert!(!ops::VM_SNAPSHOT_LIST.spec.takes_version());
}
