//! Compares every operation with what it was at `ec403936c`, before the declarations moved to their
//! resources. The route walk derives what it expects from the declarations, so it cannot see one that
//! changed. Nothing regenerates the fixture: whoever changes a line changes the contract on purpose.

use std::collections::{BTreeMap, BTreeSet};

use roost_api::{AuthKind, IfMatch, OPS, OpScope, OpSpec, PayloadKind, Rule};
use roost_auth::GuestExposure;
use serde_json::{Value, json};

const FROZEN: &str = include_str!("baseline/operations.jsonl");
const RULES: &str = include_str!("baseline/rules.txt");

fn facts(op: &OpSpec) -> Value {
    let caller = match op.auth {
        AuthKind::Public => "public",
        AuthKind::Invite => "invite",
        AuthKind::Authority => "authority",
        AuthKind::LocalAdmin => "localAdmin",
        AuthKind::Node => "node",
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
    let version = match op.version {
        IfMatch::Never => "never",
        IfMatch::Optional => "optional",
        IfMatch::Required => "required",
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
        "uses": op.uses(),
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

fn text(rule: &Rule) -> String {
    match rule {
        Rule::OnTarget(privilege) => format!("{privilege} on the target"),
        Rule::One(object, privilege) => format!("{privilege} on one: {}", object.about),
        Rule::Each(object, privilege) => format!("{privilege} on any number: {}", object.about),
        Rule::Spec(named) => format!("whatever the spec names: {named:?}"),
        Rule::InService(privilege, owner) => format!("{privilege} by the service: {owner:?}"),
    }
}

/// The frozen facts have the privileges of every operation, but not on what and in which order they
/// were checked. Each family that gets rules writes that down in the fixture.
#[test]
fn rules_say_what_the_handlers_checked() {
    let lines = RULES.lines().filter(|line| !line.starts_with('#'));
    let mut reviewed = BTreeMap::<_, Vec<_>>::new();
    for line in lines.filter(|line| !line.is_empty()) {
        match line.strip_prefix("  ") {
            None => assert!(
                reviewed.insert(line, Vec::new()).is_none(),
                "{line} is there twice"
            ),
            Some(rule) => {
                let mut last = reviewed.last_entry().expect("a rule follows an operation");
                last.get_mut().push(rule.to_owned());
            }
        }
    }
    let ruled = OPS.iter().filter(|op| !op.rules.is_empty());
    let now: BTreeMap<_, Vec<_>> = ruled
        .map(|op| (op.id, op.rules.iter().map(text).collect()))
        .collect();
    let ids: BTreeSet<_> = reviewed.keys().chain(now.keys()).collect();
    for id in ids {
        assert_eq!(now.get(id), reviewed.get(id), "{id}");
    }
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
