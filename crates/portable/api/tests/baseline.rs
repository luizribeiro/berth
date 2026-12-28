//! Compares every operation with what it was at `ec403936c`, before the declarations moved to their
//! resources. The route walk derives what it expects from the declarations, so it cannot see one that
//! changed. Nothing regenerates the fixture: whoever changes a line changes the contract on purpose.

use std::collections::{BTreeMap, BTreeSet};

use roost_api::{AuthKind, OPS, OpScope, OpSpec, PayloadKind};
use roost_auth::GuestExposure;
use serde_json::{Value, json};

const FROZEN: &str = include_str!("baseline/operations.jsonl");

fn facts(op: &OpSpec) -> Value {
    let caller = match op.auth {
        AuthKind::Public => "public",
        AuthKind::Invite => "invite",
        AuthKind::Authority => "authority",
        AuthKind::LocalAdmin => "localAdmin",
        AuthKind::Principal if op.node_only => "node",
        AuthKind::Principal => "principal",
    };
    let guest = match op.guest {
        GuestExposure::Never => "never",
        GuestExposure::SelfOnly => "self",
        GuestExposure::Granted => "granted",
    };
    let runs_on = match op.scope {
        OpScope::Local => "local",
        OpScope::Home => "home",
        OpScope::Host => "host",
        OpScope::Place => "place",
        OpScope::Fanout => "fanout",
    };
    let payload = |kind| match kind {
        PayloadKind::Empty => "empty",
        PayloadKind::Json => "json",
        PayloadKind::Bytes => "bytes",
        PayloadKind::Ndjson => "ndjson",
        PayloadKind::Upgrade => "upgrade",
    };
    // Which operations insist on it is only in their handlers.
    let version = match (op.takes_version(), op.id) {
        (false, _) => "never",
        (true, "vm.snapshot.create" | "vm.snapshot.restore" | "vm.snapshot.delete") => "required",
        (true, _) => "optional",
    };
    let alternate = (op.alternate).map(|(target, privilege)| format!("{privilege} on {target}"));
    json!({
        "id": op.id,
        "route": format!("{} {}", op.method, op.path),
        "params": op.path_params,
        "caller": caller,
        "privilege": op.privilege,
        "target": op.target,
        "alternate": alternate,
        "guest": guest,
        "runsOn": runs_on,
        "reads": op.reads(),
        "uses": op.uses,
        "version": version,
        "guardsManager": op.guards_manager(),
        "manifest": op.manifest_kind(),
        "body": payload(op.body),
        "reply": payload(op.reply),
        "showsObject": op.shows_object,
        "success": op.success,
        "summary": op.summary,
    })
}

fn by_id(rows: impl Iterator<Item = Value>) -> BTreeMap<String, Value> {
    rows.map(|row| (row["id"].to_string(), row)).collect()
}

#[test]
fn no_operation_changed_with_its_place() {
    // What an operation is in a manifest is not known here. The tests of xtask compare it.
    let frozen = by_id(FROZEN.lines().map(|row| {
        let mut row: Value = serde_json::from_str(row).unwrap();
        let declared = row.as_object_mut().unwrap().remove("declaredUnder");
        assert!(declared.is_some(), "{row}");
        row
    }));
    let now = by_id(OPS.iter().map(|op| facts(op)));
    assert_eq!((FROZEN.lines().count(), OPS.len()), (137, 137));
    let ids: BTreeSet<_> = frozen.keys().chain(now.keys()).collect();
    let wrong: Vec<_> = (ids.into_iter())
        .filter(|id| frozen.get(*id) != now.get(*id))
        .map(|id| format!("- {:?}\n+ {:?}", frozen.get(id), now.get(id)))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The router takes the first that fits, so the order of the declarations would decide otherwise.
#[test]
fn no_path_fits_two_operations() {
    let segments = |op: &OpSpec| op.path.split('/').map(str::to_owned).collect::<Vec<_>>();
    let is_open = |segment: &str| segment.starts_with('{');
    let fits = |a: &OpSpec, b: &OpSpec| {
        let (a, b) = (segments(a), segments(b));
        a.len() == b.len()
            && a.iter()
                .zip(&b)
                .all(|(a, b)| a == b || is_open(a) || is_open(b))
    };
    let mut overlaps = Vec::new();
    for (at, op) in OPS.iter().enumerate() {
        for other in &OPS[at + 1..] {
            if op.method == other.method && fits(op, other) {
                let mut pair = [op.id, other.id];
                pair.sort_unstable();
                overlaps.push(pair.join(" "));
            }
        }
    }
    overlaps.sort();
    assert_eq!(overlaps, [""; 0]);
}
