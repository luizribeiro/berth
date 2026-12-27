//! What later versions have to read: the audit log, and what nodes ask each other, because they have
//! different versions of berth while a fleet is updated.
#![allow(clippy::unwrap_used)]

use berth_api::{
    AuditRecord, NoPath, NoQuery, OPS, Op, Payload, PayloadKind, PeerKind, Verdict, ops,
};
use berth_auth::{AllowReason, DenyCode, Principal, SystemTask};
use berth_forms::{Files, Sample, again, forms};
use berth_types::{Blake3, NodeId, UnixMillis};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;

fn with<B, R>(files: Files, op: Op<NoPath, NoQuery, B, R>) -> Files
where
    B: Payload + Serialize + DeserializeOwned,
    R: Payload + Serialize + DeserializeOwned,
{
    let id = op.spec.id;
    let mut files = files;
    if B::KIND == PayloadKind::Json {
        files = files.with(format!("{id}.asks"), None, strict::<B>);
    }
    if R::KIND == PayloadKind::Json {
        files = files.with(format!("{id}.answers"), None, again::<R>);
    }
    files
}

/// A node must not do half of what another one asks for, so it refuses what it does not know.
fn strict<B: Serialize + DeserializeOwned>(sample: &Sample) -> Result<serde_json::Value, String> {
    let mut more = sample.clone();
    more.value["later"] = json!({ "only": "sundays" });
    assert!(again::<B>(&more).is_err(), "{}", sample.title);
    again::<B>(sample)
}

#[test]
fn nodes_understand_what_every_version_asks_and_answers() {
    let files = Files::new(forms!("nodes"));
    let files = with(files, ops::NODERPC_QUOTE);
    let files = with(files, ops::NODERPC_RESERVE);
    let files = with(files, ops::NODERPC_COMMIT);
    let files = with(files, ops::NODERPC_RELEASE);
    let files = with(files, ops::NODERPC_OUTCOME);
    let files = with(files, ops::NODERPC_ADVERT);
    let files = with(files, ops::NODERPC_CREATED);
    let files = with(files, ops::NODERPC_ROSTER);
    let files = with(files, ops::NODERPC_LOCATE);
    let files = with(files, ops::NODERPC_PROJECT);
    let files = with(files, ops::NODERPC_LEASE);
    let files = with(files, ops::NODERPC_SETTLE);
    let files = with(files, ops::NODERPC_UNLEASE);
    files.check();

    let asked = OPS.iter().filter(|op| op.id.starts_with("noderpc."));
    // The move uses a WebSocket, with no JSON request or response to sample.
    assert_eq!(ops::NODERPC_MOVE.spec.body, PayloadKind::Empty);
    assert_eq!(ops::NODERPC_MOVE.spec.reply, PayloadKind::Upgrade);
    assert_eq!(asked.count(), 14, "add the new operation above");
}

#[test]
fn the_audit_log_of_every_version_can_be_read() {
    let node = NodeId::new([1; 16]);
    let allow = |reason| Verdict::Allow { reason };
    let deny = |code| Verdict::Deny { code };
    let called = || "web".parse().unwrap();
    let verdicts = [
        allow(AllowReason::Acl { entry: called() }),
        allow(AllowReason::LocalAdmin),
        allow(AllowReason::SelfAccess),
        allow(AllowReason::Grant { grant: called() }),
        allow(AllowReason::Owner),
        allow(AllowReason::NodeRpc),
        allow(AllowReason::AnyPrincipal),
        allow(AllowReason::Invite),
        allow(AllowReason::Authority),
        allow(AllowReason::System(SystemTask::TtlReaper)),
        allow(AllowReason::System(SystemTask::TtlStop)),
        allow(AllowReason::System(SystemTask::Reconcile)),
        allow(AllowReason::System(SystemTask::Autostart)),
        deny(DenyCode::NoRole),
        deny(DenyCode::GuestNever),
        deny(DenyCode::NotOwned),
        deny(DenyCode::NotSelf),
        deny(DenyCode::NoGrant),
        deny(DenyCode::CreatorLost),
        deny(DenyCode::CeilingExceeded {
            field: "vmVcpus".to_owned(),
        }),
        deny(DenyCode::UseDenied { index: 1 }),
        deny(DenyCode::ManagedByOther),
        deny(DenyCode::Escalation),
        deny(DenyCode::LastAdmin),
        deny(DenyCode::Disabled),
        deny(DenyCode::Revoked),
        deny(DenyCode::Expired),
        deny(DenyCode::WrongOp),
        deny(DenyCode::NeedsUpdate),
        Verdict::Unauthenticated {
            reason: "there is no signature".to_owned(),
        },
        Verdict::Refused {
            reason: "too many connections".to_owned(),
        },
    ];
    let peers = [
        PeerKind::LocalSocket,
        PeerKind::Fleet,
        PeerKind::Guest,
        PeerKind::Relay,
        PeerKind::System,
    ];
    let samples: Vec<_> = (verdicts.into_iter().zip(peers.into_iter().cycle()))
        .map(|(verdict, peer)| {
            let is_known = !matches!(verdict, Verdict::Unauthenticated { .. });
            let record = AuditRecord {
                at: UnixMillis(1_798_160_400_000),
                node,
                request_id: "01".to_owned(),
                principal: is_known.then_some(Principal::Node { node }),
                op: "vm.create".to_owned(),
                target: "/projects/lab".to_owned(),
                verdict,
                peer,
                proof: is_known.then(|| Blake3::of(b"proof")),
                count: 3,
            };
            Sample::new("record", serde_json::to_value(record).unwrap())
        })
        .collect();
    forms!("audit").check(&samples, again::<AuditRecord>);
}
