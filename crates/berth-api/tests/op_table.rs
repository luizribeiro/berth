use std::collections::BTreeSet;

use berth_api::{
    AuthKind, ImagePath, Method, OPS, OpScope, OpSpec, PayloadKind, VmPath, find, ops,
};
use berth_auth::GuestExposure;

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
            "sandbox.run",
            "vm.connect",
            "vm.console",
            "vm.create",
            "vm.delete",
            "vm.exec",
            "vm.get",
            "vm.list",
            "vm.reset",
            "vm.restart",
            "vm.start",
            "vm.stop",
        ]
        .into()
    );
}

#[test]
fn node_rpc_is_closed_to_everyone_else() {
    for op in OPS.iter().filter(|op| op.path.starts_with("/v1/node/")) {
        assert!(op.node_only, "{op:?}");
        assert_eq!(op.guest, GuestExposure::Never, "{op:?}");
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
