//! What nobody may ask on some channels, whatever they bring along. An operation that asks nobody who
//! calls has its proof in the body, so only the channel says that a guest sent it.

use bytes::Bytes;
use http::{Request, StatusCode};
use roost_api::{AcceptInvite, AppendChange, AuthKind, NodeSettings, OPS, OpSpec, ops};
use roost_auth::{GuestExposure, Signed, Signer as _};
use roost_fleet_core::{Admitted, InviteAccept, InviteKind, Origin, RosterOp};
use roost_service::{
    FleetService as _,
    testing::{AUTHORITY, key},
};
use roost_transport::PeerIdentity;
use roost_types::{Arch, Labels};
use serde_json::{Value, json};

use crate::{
    asks_who,
    world::{Caller, ONCE, World, is_unwritten, name, present, request},
};

/// A node that is in no fleet yet.
const NEW: u8 = 53;

/// A change of the fleet that its authority signed.
fn change(world: &World) -> AppendChange {
    let op = RosterOp::RemoveNode { node: world.attic };
    let roster = world.fleet.roster();
    let change = roster.next(op, world.deps.clock.now(), Origin::Authority);
    AppendChange::Change(Signed::sign(&change, &key(AUTHORITY)).unwrap())
}

/// An invite that nobody used yet, with a new node that accepts it.
fn accept(world: &World) -> AcceptInvite {
    let invite = world.invite(InviteKind::Node {
        labels: Labels::default(),
        pools: [].into(),
        explicit_only: false,
    });
    let accept = InviteAccept {
        invite: invite.peek_unverified().unwrap().id,
        name: name("cellar"),
        sign_key: key(NEW).public(),
        transport_key: Some([NEW; 32]),
        arch: Some(Arch::X86_64),
    };
    AcceptInvite {
        invite,
        accept: Signed::sign(&accept, &key(ONCE)).unwrap(),
        addrs: Vec::new(),
    }
}

/// A request with all the proof that the operation wants.
fn proven(world: &World, op: &OpSpec) -> Request<Bytes> {
    let body = match op.id {
        "roster.append" => json!(change(world)),
        "invite.accept" => json!(accept(world)),
        _ => Value::Null,
    };
    request(op.method.key(), op.path, &body)
}

#[tokio::test(flavor = "multi_thread")]
async fn no_guest_calls_what_is_for_no_guest_whoever_signed_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    for op in (OPS.iter()).filter(|op| !asks_who(op) && op.guest == GuestExposure::Never) {
        let refused = world.send(guest, proven(&world, op)).await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "{op:?}: {}",
            refused.body
        );
        let taken = world
            .send(world.peer(Caller::Admin), proven(&world, op))
            .await;
        assert!(
            taken.status == StatusCode::OK || is_unwritten(&taken),
            "{op:?}: {}",
            taken.body
        );
    }
}

/// Whoever joined comes back with a key of its own.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_comes_with_an_invite_only_joins() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let invite = accept(&world).invite.peek_unverified().unwrap().id;
    let invited = PeerIdentity::Endpoint {
        key: [NEW; 32],
        admitted: Admitted::Invite(invite),
    };
    let is_closed = |op: &OpSpec| !matches!(op.auth, AuthKind::Public | AuthKind::Invite);
    for op in OPS.iter().filter(|op| is_closed(op)) {
        let request = if asks_who(op) {
            // The signature of an administrator does not help.
            let mut request = world.call(op, &web);
            let proof = world.proof(Caller::Admin.signer().unwrap(), op, &request);
            present(&mut request, &proof, &Caller::Admin.key().unwrap());
            request
        } else {
            proven(&world, op)
        };
        let refused = world.send(invited, request).await;
        let (status, body) = (refused.status, refused.body);
        assert_eq!(status, StatusCode::FORBIDDEN, "{op:?}: {body}");
    }
    // The fleet of these tests lets nobody in, but the request gets there.
    for (peer, op) in [
        (invited, ops::INVITE_ACCEPT.spec),
        (world.peer(Caller::Node), ops::ROSTER_APPEND.spec),
    ] {
        let taken = world.send(peer, proven(&world, op)).await;
        assert!(is_unwritten(&taken), "{op:?}: {}", taken.body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_can_answer_no_guest_at_all() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    let look = async || {
        let get = request("GET", ops::SELF_GET.spec.path, &Value::Null);
        world.send(guest, get).await
    };
    let shown = look().await;
    assert_ne!(shown.status, StatusCode::FORBIDDEN, "{}", shown.body);
    world.fleet.set_settings(NodeSettings {
        guest_api: false,
        ..NodeSettings::default()
    });
    let refused = look().await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
}
