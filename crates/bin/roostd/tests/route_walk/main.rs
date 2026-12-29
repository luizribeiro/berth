//! Every operation, asked by everybody who can call. What they get follows from what the operation
//! table declares and from nothing else.
#![allow(clippy::unwrap_used)]
// Without the packaged image worker a Mac takes no image. The tests that need one are only for Linux,
// and what nothing else uses is left over there.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

mod backups;
mod bodies;
mod credentials;
mod events;
mod fakes;
mod guests;
mod images;
mod limits;
mod moving;
mod nesting;
mod order;
mod peers;
mod permits;
mod projects;
mod reach;
mod refusals;
mod settings;
mod silence;
mod streams;
mod visibility;
mod world;

use std::{io, path::PathBuf};

use http::StatusCode;
use roost_api::{AuthKind, Method, OPS, OpScope, OpSpec, PROOF_HEADER, ProblemCode, Verdict, ops};
use roost_auth::{
    BuiltinRole, ChannelPrincipal, Creator, GrantResolved, GuestExposure, PolicyKind, PolicySpec,
    Privilege, RequestTarget, SignerId, TargetKind,
};
use roost_fleet_core::Admitted;
use roost_service::{Clock as _, Deps, FleetService as _, SystemClock, testing::key};
use roost_transport::PeerIdentity;
use roost_types::{DeviceId, UnixMillis, VmId};
use roostd::{api::Api, wiring::services};
use serde_json::Value;

use world::{
    ATTIC, Caller, NOBODY, World, code, for_root, is_unwritten, lost, name, present, request, root,
    stranger,
};

async fn new_api(deps: Deps) -> Api {
    Api::new(deps).await.unwrap()
}

fn worker_program() -> io::Result<PathBuf> {
    Ok(env!("CARGO_BIN_EXE_roostd").into())
}

fn json<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn asks_who(spec: &OpSpec) -> bool {
    matches!(
        spec.auth,
        AuthKind::LocalAdmin | AuthKind::Node | AuthKind::Principal
    )
}

fn is_list(spec: &OpSpec) -> bool {
    spec.id.ends_with(".list") && !matches!(spec.id, "audit.list" | "vm.snapshot.list")
        || spec.id == "event.watch"
}

/// Whether the caller gets past the decision. Whatever the service says then is not its business.
fn passes(caller: Caller, spec: &OpSpec) -> bool {
    let may_view = |privilege| BuiltinRole::Viewer.privileges().contains(&privilege);
    if caller == Caller::Guest {
        return match spec.guest {
            GuestExposure::Never => false,
            // Only a VM that is deleted at its end may delete itself.
            GuestExposure::SelfOnly => spec.id != "self.delete",
            GuestExposure::Granted => is_list(spec),
        };
    }
    if spec.auth == AuthKind::LocalAdmin {
        return caller == Caller::Root;
    }
    if spec.auth == AuthKind::Node {
        // A guest asks for the one, and the home node for the other.
        let is_for_others = ["noderpc.lease", "noderpc.project"].contains(&spec.id);
        return caller == Caller::Node && !is_for_others;
    }
    if spec.target == TargetKind::Workload {
        return false;
    }
    let Some(privilege) = spec.privilege else {
        return true;
    };
    if is_list(spec) {
        return true;
    }
    // The requests of the walk change who gets into the guest, where they can.
    let lets_in = spec.uses().contains(&Privilege::VmCredentials);
    // Whoever has a copy of a disk sees everything on it.
    let may_copy = match spec.id {
        "vm.clone" => may_view(Privilege::VmConfigure),
        "image.export" => may_view(Privilege::ImageUse),
        _ => true,
    };
    match caller {
        Caller::Root | Caller::Admin => true,
        Caller::Viewer
        | Caller::Ceiling
        | Caller::Token
        | Caller::LocalViewer
        | Caller::Service => may_view(privilege) && may_copy,
        Caller::Keyless => BuiltinRole::Operator.privileges().contains(&privilege) && !lets_in,
        Caller::ForeignOperator | Caller::Node | Caller::Guest => false,
    }
}

const REFUSED: [StatusCode; 4] = [
    StatusCode::UNAUTHORIZED,
    StatusCode::FORBIDDEN,
    StatusCode::MISDIRECTED_REQUEST,
    StatusCode::INTERNAL_SERVER_ERROR,
];

/// In the order of the frozen facts. Each operation changes what the next ones find, and where one is
/// declared must not show in the recorded decisions.
fn in_frozen_order() -> Vec<&'static OpSpec> {
    let frozen = include_str!("../../../../portable/api/tests/baseline/operations.jsonl");
    let at = |spec: &OpSpec| {
        let id = format!(r#""id":"{}""#, spec.id);
        let mut rows = frozen.lines();
        rows.position(|row| row.contains(&id)).unwrap_or(usize::MAX)
    };
    let mut all = OPS.to_vec();
    all.sort_by_key(|spec| at(spec));
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn everybody_gets_what_the_operation_declares() {
    let world = World::new().await;
    let guest = world.vm("guest").await;
    world.guest_is(&guest).await;
    let web = world.vm("web").await;
    world.fill_lists();
    // Whoever passes changes this one.
    let mut spare = world.vm("spare").await;
    let mut spares = 1..;
    let mut wrong = Vec::new();
    for spec in in_frozen_order().into_iter().filter(|spec| asks_who(spec)) {
        for caller in Caller::ALL {
            let passes = passes(caller, spec);
            let request = world.call(spec, if passes { &spare } else { &web });
            if passes && spec.path_params.contains(&"vm") {
                // What the last one began could still keep it from everybody else.
                world.idle(&spare).await;
            }
            // Whoever signs a create chooses the id of the VM, and nobody else does.
            let answer = if spec.id == "vm.create" && caller.signer().is_some() {
                world.create_as(caller, "new", &serde_json::json!({})).await
            } else {
                world.ask(caller, spec, request).await
            };
            if passes && spec.id == "vm.delete" {
                let next = spares.next().unwrap();
                spare = world.vm(&format!("spare-{next}")).await;
            }
            let as_declared = if caller == Caller::Node && spec.scope == OpScope::Place {
                // No proof of a node is one for this.
                answer.status == StatusCode::UNAUTHORIZED
            } else if passes || is_unwritten(&answer) {
                // Nobody decides about a request that cannot be read.
                !REFUSED.contains(&answer.status) && answer.status != StatusCode::BAD_REQUEST
            } else {
                answer.status == StatusCode::FORBIDDEN
                    && code(&answer.body) == Some(ProblemCode::Forbidden)
            };
            if !as_declared {
                let (status, body) = (answer.status, answer.body);
                wrong.push(format!("{caller:?} {} {passes}: {status} {body}", spec.id));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let after = world.idle(&web).await;
    assert_eq!(
        (after.spec, after.metadata.generation),
        (web.spec, web.metadata.generation)
    );
}

/// How a request can fail to prove who sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Forged {
    NoProof,
    Garbage,
    TwoProofs,
    BadSignature,
    OtherNode,
    OtherPath,
    OtherBody,
    OtherFleet,
    Expired,
    TooLong,
    FromTheFuture,
    BeforeTheStart,
    Replayed,
    UnknownDevice,
    RevokedDevice,
    /// Only a node speaks for others.
    OnBehalf,
}

const FORGED: [Forged; 16] = [
    Forged::NoProof,
    Forged::Garbage,
    Forged::TwoProofs,
    Forged::BadSignature,
    Forged::OtherNode,
    Forged::OtherPath,
    Forged::OtherBody,
    Forged::OtherFleet,
    Forged::Expired,
    Forged::TooLong,
    Forged::FromTheFuture,
    Forged::BeforeTheStart,
    Forged::Replayed,
    Forged::UnknownDevice,
    Forged::RevokedDevice,
    Forged::OnBehalf,
];

#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_in_with_a_bad_proof() {
    let before_start = SystemClock::default().now();
    let world = World::new().await;
    let web = world.vm("web").await;
    let admin = Caller::Admin.signer().unwrap();
    let mut by_root = FORGED[1..].iter().cycle();
    for spec in OPS.iter().filter(|spec| asks_who(spec)) {
        let by_root = *by_root.next().unwrap();
        for forged in FORGED {
            let mut request = world.call(spec, &web);
            let mut key = Caller::Admin.key().unwrap();
            let mut proof = world.proof(admin, spec, &request);
            match forged {
                Forged::NoProof
                | Forged::Garbage
                | Forged::TwoProofs
                | Forged::BadSignature
                | Forged::Replayed => {}
                Forged::OtherNode => {
                    proof.target = match proof.target {
                        RequestTarget::Node(_) => RequestTarget::Node(world.attic),
                        RequestTarget::Place { nodes, .. } => RequestTarget::Place {
                            via: world.attic,
                            nodes,
                        },
                        RequestTarget::Fanout { .. } => RequestTarget::Fanout { via: world.attic },
                    };
                }
                Forged::OtherPath => proof.path_and_query.push_str("?x=y"),
                Forged::OtherBody => {
                    proof.body = roost_auth::BodyDigest::Blake3(roost_types::Blake3::of(b"other"));
                }
                Forged::OtherFleet => proof.fleet = roost_types::FleetId::new([9; 16]),
                Forged::Expired => {
                    proof.iat = UnixMillis(proof.iat.0 - 120_000);
                    proof.exp = UnixMillis(proof.exp.0 - 120_000);
                }
                Forged::TooLong => proof.exp = UnixMillis(proof.exp.0 + 86_400_000),
                Forged::FromTheFuture => {
                    proof.iat = UnixMillis(proof.iat.0 + 120_000);
                    proof.exp = UnixMillis(proof.exp.0 + 120_000);
                }
                Forged::BeforeTheStart => proof.iat = UnixMillis(before_start.0 - 1),
                Forged::UnknownDevice => {
                    key = roost_service::testing::key(NOBODY);
                    let id = DeviceId::from_digest(&roost_auth::Signer::public(&key).digest());
                    proof.signer = SignerId::Device(id);
                }
                Forged::RevokedDevice => (proof.signer, key) = lost(),
                Forged::OnBehalf => proof.on_behalf = Some(for_root()),
            }
            if matches!(forged, Forged::BadSignature) {
                key = roost_service::testing::key(NOBODY);
            }
            present(&mut request, &proof, &key);
            let headers = request.headers_mut();
            match forged {
                Forged::NoProof => drop(headers.remove(PROOF_HEADER)),
                Forged::Garbage => drop(headers.insert(PROOF_HEADER, "garbage".parse().unwrap())),
                Forged::TwoProofs => {
                    let proof = headers[PROOF_HEADER].clone();
                    headers.append(PROOF_HEADER, proof);
                }
                Forged::Replayed => {
                    // Any request uses the nonce up, whatever it was for.
                    let mut first = self::request("GET", "/v1/whoami", &Value::Null);
                    let mut other = proof.clone();
                    other.method = "GET".to_owned();
                    other.path_and_query = "/v1/whoami".to_owned();
                    other.body = roost_auth::BodyDigest::Empty;
                    other.headers = roost_auth::headers_digest(&[]);
                    other.target = RequestTarget::Node(world.me());
                    present(&mut first, &other, &key);
                    let peer = world.peer(Caller::Admin);
                    let answer = world.send(peer, first).await;
                    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
                }
                _ => {}
            }
            // Not even the administrator of the node is believed with it. Whoever fails too often has
            // to wait, so each attempt comes from somebody else, and root only tries some.
            let somebody = PeerIdentity::Endpoint {
                key: rand::random(),
                admitted: Admitted::Signer(admin),
            };
            let root = (forged == by_root).then(root);
            for peer in [Some(somebody), root].into_iter().flatten() {
                let answer = world.send(peer, request.clone()).await;
                let what = format!("{} {forged:?}: {}", spec.id, answer.body);
                assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{what}");
                assert!(code(&answer.body).is_some(), "{what}");
            }
        }
        let answer = world.send(stranger(), world.call(spec, &web)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", spec.id);
    }
    let after = world.idle(&web).await;
    assert_eq!(after, web);
    let log = world.audit().await;
    let refused = |claim: &str| {
        let refused = log.iter().filter(|record| {
            matches!(record.verdict, Verdict::Unauthenticated { .. })
                && record.target.contains(claim)
        });
        refused.count()
    };
    assert!(refused("") > 10);
    // Whoever reads the log can tell who tried, as far as anybody knows.
    let PeerIdentity::Unix { uid, .. } = stranger() else {
        panic!("a stranger has an account");
    };
    assert!(refused(&format!("from uid {uid}")) > 0);
    assert!(refused(&format!("as {admin}")) > 0);
}

/// Whoever can call an operation without saying who it is.
#[tokio::test]
async fn what_everybody_may_ask_changes_nothing() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let before = world.fleet.roster().head();
    for spec in OPS.iter().filter(|spec| !asks_who(spec)) {
        let request = world.call(spec, &web);
        let answer = world.send(world.peer(Caller::Admin), request).await;
        match spec.auth {
            AuthKind::Public => {
                assert_eq!(answer.status, StatusCode::OK, "{}", spec.id);
                assert_eq!(spec.method, Method::Get);
            }
            _ => assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", spec.id),
        }
    }
    assert_eq!(world.fleet.roster().head(), before);
}

/// Changes of the fleet and of its policy are for the home node.
#[tokio::test(flavor = "multi_thread")]
async fn another_node_than_the_home_changes_no_policy() {
    let world = World::new().await;
    let guest = world.vm("guest").await;
    world.guest_is(&guest).await;
    world.fleet.move_home(world.attic);
    let before = world.fleet.roster().head();
    for spec in OPS.iter().filter(|spec| spec.scope == OpScope::Home) {
        if !asks_who(spec) || spec.auth == AuthKind::Node {
            continue;
        }
        let answer = world
            .ask(Caller::Admin, spec, world.call(spec, &guest))
            .await;
        assert_eq!(
            answer.status,
            StatusCode::MISDIRECTED_REQUEST,
            "{}",
            spec.id
        );
        let hint = answer.body["hint"].as_str().unwrap();
        assert_eq!(hint, world.attic.to_string(), "{}", spec.id);
        // Nobody here can sign for a caller on this node's own socket, so the node does.
        for caller in [Caller::Root, Caller::LocalViewer] {
            world.fleet.forwarded.lock().unwrap().clear();
            let answer = world.ask(caller, spec, world.call(spec, &guest)).await;
            let forwarded = world.fleet.forwarded.lock().unwrap().clone();
            let [forwarded] = &forwarded[..] else {
                panic!("{}: {}", spec.id, answer.body);
            };
            assert_eq!(forwarded.node, world.attic);
        }
        let answer = world
            .ask(Caller::Guest, spec, world.call(spec, &guest))
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", spec.id);
    }
    assert_eq!(world.fleet.roster().head(), before);
}

/// A node may speak for whoever is on its own channels, and gets no more than they would.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_speaks_for_its_own_callers_and_not_for_others() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let peer = world.guest_is(&web).await;
    let own_guest = world.guest.0.lock().unwrap().clone().unwrap();
    let on_attic = {
        let mut guest = own_guest.clone();
        let creator = guest.chain.root.clone();
        // Another VM, because each has its own budget.
        guest.vm = VmId::new(world.deps.clock.now(), [7; 10]);
        guest.node = world.attic;
        guest.chain = roost_auth::OwnerChain::new(creator, guest.vm, world.attic);
        guest
    };
    let speak = async |spec: &OpSpec, whom| {
        let mut request = world.call(spec, &web);
        let mut proof = world.proof(Caller::Node.signer().unwrap(), spec, &request);
        proof.on_behalf = Some(whom);
        present(&mut request, &proof, &key(ATTIC));
        world.send(world.peer(Caller::Node), request).await
    };
    let guest = ChannelPrincipal::Workload;
    for spec in OPS.iter().filter(|spec| spec.auth == AuthKind::Node) {
        let answer = speak(spec, guest(on_attic.clone())).await;
        let body = answer.body;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}: {body}", spec.id);
        let answer = speak(spec, for_root()).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", spec.id);
        // The guest itself, on its own channel, with or without the proof of a device.
        for forges in [false, true] {
            let mut request = world.call(spec, &web);
            if forges {
                let proof = world.proof(Caller::Admin.signer().unwrap(), spec, &request);
                present(&mut request, &proof, &Caller::Admin.key().unwrap());
            }
            let answer = world.send(peer, request).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", spec.id);
        }
    }
    // Only a grant gives it capacity, and nothing else that nodes may do.
    let spec = serde_json::json!({ "project": "lab", "bind": [on_attic.vm] });
    world.fleet.put(
        "agents",
        &PolicySpec::Grant {
            spec: Box::new(json(spec)),
            resolved: GrantResolved {
                creator: Creator::User(world.fleet.unique(PolicyKind::User, "alice")),
                bound: [(on_attic.vm, world.attic)].into(),
                images: [].into(),
            },
        },
    );
    for spec in OPS.iter().filter(|spec| spec.auth == AuthKind::Node) {
        let answer = speak(spec, guest(on_attic.clone())).await;
        let gets_through = is_unwritten(&answer);
        assert_eq!(gets_through, spec.id == "noderpc.lease", "{}", answer.body);
    }
    // The guest runs here, so the other node cannot know who it is.
    let answer = speak(ops::VM_LIST.spec, guest(own_guest)).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.body);
    // Root of another node is an administrator there and nobody here.
    let answer = speak(ops::VM_GET.spec, for_root()).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.body);

    // An account there is the user that the policy says, with the rights of that user.
    let vera = roost_auth::UserSpec {
        local_uids: [(name("attic"), 1000)].into(),
        ..Default::default()
    };
    world.fleet.put("vera", &PolicySpec::User(vera));
    let account = |uid, called: &str| ChannelPrincipal::LocalUser {
        uid,
        user: name(called),
    };
    for (op, whom, expected) in [
        (ops::VM_GET.spec, account(1000, "vera"), StatusCode::OK),
        (
            ops::VM_STOP.spec,
            account(1000, "vera"),
            StatusCode::FORBIDDEN,
        ),
        (
            ops::VM_GET.spec,
            account(1001, "vera"),
            StatusCode::UNAUTHORIZED,
        ),
        (
            ops::VM_GET.spec,
            account(1000, "alice"),
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let answer = speak(op, whom.clone()).await;
        assert_eq!(
            answer.status, expected,
            "{} {whom:?} {}",
            op.id, answer.body
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_even_on_paper_needs_rights_to_the_source_and_to_the_destination() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/v1/vms/{}/move", web.metadata.id);
    let spec = ops::VM_MOVE.spec;
    let both = serde_json::json!({ "to": world.attic, "dryRun": true, "cancel": true });
    let invalid = world
        .ask(Caller::Admin, spec, request("POST", &path, &both))
        .await;
    assert_eq!(code(&invalid.body), Some(ProblemCode::Invalid));

    let mut switch = serde_json::json!({"to":world.attic,"switchBackend":{"to":"vz"}});
    for cancel in [true, false] {
        switch["cancel"] = cancel.into();
        let reply = world
            .ask(Caller::Admin, spec, request("POST", &path, &switch))
            .await;
        assert_eq!(code(&reply.body), Some(ProblemCode::Invalid));
    }
    switch["dryRun"] = true.into();
    let denied = world
        .ask(Caller::Keyless, spec, request("POST", &path, &switch))
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    assert!(
        denied.body["detail"]
            .as_str()
            .unwrap()
            .contains(Privilege::VmCredentials.key())
    );

    for missing in [
        Privilege::VmPower,
        Privilege::VmCreate,
        Privilege::NodeTarget,
        Privilege::NetworkUse,
    ] {
        let mut privileges = BuiltinRole::Operator.privileges();
        privileges.remove(&missing);
        let role = roost_auth::RoleSpec {
            privileges,
            ..Default::default()
        };
        world.fleet.put("keyless", &PolicySpec::Role(role));
        let answer = world
            .ask(Caller::Keyless, spec, world.call(spec, &web))
            .await;
        assert_eq!(
            answer.status,
            StatusCode::FORBIDDEN,
            "{missing}: {}",
            answer.body
        );
        let detail = answer.body["detail"].as_str().unwrap();
        assert!(detail.contains(missing.key()), "{missing}: {detail}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_needs_the_version_and_the_right_to_use_its_storage() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for op in [
        ops::VM_SNAPSHOT_CREATE.spec,
        ops::VM_SNAPSHOT_RESTORE.spec,
        ops::VM_SNAPSHOT_DELETE.spec,
    ] {
        let missing = world.ask(Caller::Admin, op, world.call(op, &web)).await;
        assert_eq!(
            code(&missing.body),
            Some(ProblemCode::PreconditionFailed),
            "{}",
            missing.body
        );
        let mut stale = world.call(op, &web);
        stale
            .headers_mut()
            .insert(http::header::IF_MATCH, r#""stale""#.parse().unwrap());
        let refused = world.ask(Caller::Admin, op, stale).await;
        assert_eq!(
            code(&refused.body),
            Some(ProblemCode::PreconditionFailed),
            "{}",
            refused.body
        );
    }
    let mut rights = BuiltinRole::Operator.privileges();
    rights.remove(&Privilege::StorageUse);
    let role = roost_auth::RoleSpec {
        privileges: rights,
        ..Default::default()
    };
    world.fleet.put("keyless", &PolicySpec::Role(role));
    for op in [ops::VM_SNAPSHOT_CREATE.spec, ops::VM_SNAPSHOT_RESTORE.spec] {
        let denied = world.ask(Caller::Keyless, op, world.call(op, &web)).await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
        assert!(
            denied.body["detail"]
                .as_str()
                .unwrap()
                .contains(Privilege::StorageUse.key()),
            "{}",
            denied.body
        );
    }
}
