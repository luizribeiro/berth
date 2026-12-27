//! Coming in with an invite.

use std::sync::atomic::Ordering;

use berth_api::{InviteState, Method, Problem, ProblemCode, RosterPage};
use berth_auth::{PolicyKind, RequestTarget, Signed, SignerId, Target};
use berth_fleet_core::{InviteAccept, InviteToken, Origin, RosterOp};
use berth_service::{NodeConfig, WriteOptions};
use berth_types::{DeviceId, InviteId, Millis};
use proptest::prelude::*;

use super::{
    rosters::{put_user, submit},
    world::{DEVICE, World, eventually, key, name},
};
use crate::{
    join::parse_token,
    membership::origin,
    peers::{CallError, parse, refusal, request},
};

const HOUR: Millis = Millis(3_600_000);

async fn state_of(world: &World, id: InviteId) -> InviteState {
    let home = &world.nodes[0].fleet.fleet;
    let invites = home.invites(&World::alice()).await.unwrap();
    invites.iter().find(|invite| invite.id == id).unwrap().state
}

async fn revoke(world: &World, id: InviteId) -> Result<(), Problem> {
    let home = &world.nodes[0];
    let target = home.fleet.fleet.invite_target(id).await.unwrap();
    let permit = home.permit("invite.delete", &World::alice(), &target)?;
    home.fleet.fleet.revoke_invite(&permit).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_works_once() {
    let world = World::new(&["berth-1", "berth-2", "berth-3"]).await;
    world.claim(0).await.unwrap();
    let (grant, token) = world.node_invite();
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Open);
    let fleet = world.join_with(1, &token).await.unwrap();
    assert_eq!(fleet.id, world.nodes[0].roster().fleet_id());
    assert_eq!(state_of(&world, id).await, InviteState::Used);

    let own = world.nodes[2].roster().fleet_id();
    let refused = world.join_with(2, &token).await.unwrap_err();
    assert_eq!(refused.status, 403, "{refused:?}");
    assert_eq!(world.nodes[2].roster().fleet_id(), own);

    // Only removing the node undoes a join.
    let refused = revoke(&world, id).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_does_not_waste_the_invite() {
    let world = World::new(&["berth-1", "berth-1"]).await;
    world.claim(0).await.unwrap();
    let (grant, token) = world.node_invite();
    world.announce(grant).await.unwrap();
    let taken = world.join_with(1, &token).await.unwrap_err();
    assert_eq!(taken.code, ProblemCode::AlreadyExists, "{taken:?}");
    assert!(taken.hint.unwrap().contains("`--name`"));
    world
        .join_as(1, &token, Some(name("berth-2")))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_was_removed_while_it_was_off_can_join_again() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    world.nodes[2].power_off();
    let home = &world.nodes[0];
    let its = home.node_target(world.nodes[2].id());
    let permit = home.permit("node.delete", &World::alice(), &its).unwrap();
    (home
        .fleet
        .fleet
        .remove_node(&permit, WriteOptions::default()))
    .await
    .unwrap();
    let (grant, token) = world.node_invite();
    world.announce(grant).await.unwrap();

    // As far as it knows, others still count on it.
    assert!(world.nodes[2].roster().node(&world.nodes[2].id()).is_some());
    world.nodes[2].turned_away.store(true, Ordering::SeqCst);
    world.nodes[2].power_on();
    world.join_with(2, &token).await.unwrap();
    world.nodes[2].turned_away.store(false, Ordering::SeqCst);
    world.agree().await;
    assert!(home.roster().node(&world.nodes[2].id()).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_does_not_waste_the_invite() {
    let world = World::new(&["berth-1", "berth-2"]).await;
    world.claim(0).await.unwrap();
    let (grant, token) = world.node_invite();
    world.announce(grant).await.unwrap();
    world.nodes[0].die_at("/v1/fleet/accept", super::world::Dies::After);
    let lost = world.join_with(1, &token).await.unwrap_err();
    assert_eq!(lost.code, ProblemCode::HomeUnreachable);
    assert!(world.nodes[0].roster().node(&world.nodes[1].id()).is_some());
    world.nodes[0].power_on();
    world.join_with(1, &token).await.unwrap();
    world.agree().await;
    assert_eq!(world.nodes[0].roster().nodes().count(), 2);

    // Once it is removed, the same invite tells it nothing more about the fleet.
    let gone = world.nodes[1].id();
    let permit = (world.nodes[0]).as_root("node.delete", &world.nodes[0].node_target(gone));
    (world.nodes[0]
        .fleet
        .fleet
        .remove_node(&permit, WriteOptions::default()))
    .await
    .unwrap();
    eventually("the node knows that it is out", async || {
        world.nodes[1].roster().node(&gone).is_none()
    })
    .await;
    let refused = world.join_with(1, &token).await.unwrap_err();
    assert_eq!(refused.status, 403, "{refused:?}");

    // Its own administrator can still bring it into a fleet, also into the same one.
    world.join(1).await.unwrap();
    world.agree().await;
    assert!(world.nodes[0].roster().node(&gone).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_invite_lets_nobody_in() {
    let world = World::new(&["berth-1", "berth-2"]).await;
    world.claim(0).await.unwrap();
    let (grant, token) = world.node_invite();
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant).await.unwrap();
    revoke(&world, id).await.unwrap();
    revoke(&world, id).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Revoked);
    assert_eq!(world.join_with(1, &token).await.unwrap_err().status, 403);

    let (grant, token) = world.node_invite();
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant.clone()).await.unwrap();
    world.clock.skip(HOUR);
    assert_eq!(state_of(&world, id).await, InviteState::Expired);
    assert_eq!(world.join_with(1, &token).await.unwrap_err().status, 403);
    assert!(world.announce(grant).await.is_err());
    assert_eq!(world.nodes[0].roster().nodes().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_needs_an_authority() {
    let world = World::fleet(&["berth-1"]).await;
    let (grant, token) = world.node_invite();
    let grant = grant.peek_unverified().unwrap();
    let forged = Signed::sign(&grant, &key(DEVICE)).unwrap();
    assert_eq!(
        world.announce(forged.clone()).await.unwrap_err().status,
        403
    );
    let accept = InviteAccept {
        invite: grant.id,
        name: name("berth-9"),
        sign_key: berth_auth::Signer::public(&key(9)),
        transport_key: Some([9; 32]),
        arch: Some(berth_types::Arch::X86_64),
    };
    let once = berth_auth::SoftwareKey::from_secret(token.secret.expose()).unwrap();
    let accept = berth_api::AcceptInvite {
        invite: forged,
        accept: Signed::sign(&accept, &once).unwrap(),
        addrs: Vec::new(),
    };
    let refused = world.nodes[0].fleet.fleet.accept(accept).await;
    assert_eq!(refused.unwrap_err().status, 403);
}

const PHONE: u8 = 150;

/// Uses an invite for a device.
async fn bring_phone(world: &World, token: &InviteToken) -> Result<RosterPage, Problem> {
    let accept = InviteAccept {
        invite: token.grant.peek_unverified().unwrap().id,
        name: name("phone"),
        sign_key: berth_auth::Signer::public(&key(PHONE)),
        transport_key: None,
        arch: None,
    };
    let once = berth_auth::SoftwareKey::from_secret(token.secret.expose()).unwrap();
    let accept = berth_api::AcceptInvite {
        invite: token.grant.clone(),
        accept: Signed::sign(&accept, &once).unwrap(),
        addrs: Vec::new(),
    };
    world.nodes[0].fleet.fleet.accept(accept).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_joins_with_an_invite() {
    let world = World::fleet(&["berth-1"]).await;
    let (grant, token) = world.invite(world.a_device_of("alice"), HOUR);
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant.clone()).await.unwrap();
    let target = world.nodes[0].fleet.fleet.invite_target(id).await.unwrap();
    assert_eq!(target.kind, berth_auth::TargetKind::Key);
    bring_phone(&world, &token).await.unwrap();
    let phone = berth_auth::Signer::public(&key(PHONE));
    let phone = SignerId::Device(DeviceId::from_digest(&phone.digest()));
    let key = berth_auth::KeyDirectory::key(&*world.nodes[0].roster(), &phone);
    assert_eq!(key.unwrap().owner, Some(name("alice")));
    let refused = world.join_with(0, &token).await.unwrap_err();
    assert!(refused.detail.contains("other") || refused.detail.contains("device"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_is_not_for_the_next_user_of_that_name() {
    let world = World::fleet(&["berth-1"]).await;
    let home = &world.nodes[0];
    submit(home, put_user("bob")).await.unwrap();
    let (grant, token) = world.invite(world.a_device_of("bob"), HOUR);
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Open);

    let delete = RosterOp::DeletePolicy {
        kind: PolicyKind::User,
        name: name("bob"),
    };
    submit(home, delete).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Void);
    submit(home, put_user("bob")).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Void);
    let refused = bring_phone(&world, &token).await.unwrap_err();
    assert_eq!(refused.status, 422);
    assert!(
        refused.detail.contains("the user bob was deleted"),
        "{refused:?}"
    );

    let (grant, token) = world.invite(world.a_device_of("bob"), HOUR);
    let id = grant.peek_unverified().unwrap().id;
    world.announce(grant).await.unwrap();
    bring_phone(&world, &token).await.unwrap();
    assert_eq!(state_of(&world, id).await, InviteState::Used);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_joins_by_itself_with_the_token_in_a_file() {
    let mut world = World::new(&["berth-1"]).await;
    world.claim(0).await.unwrap();
    let (grant, token) = world.node_invite();
    world.announce(grant).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    let config = NodeConfig::parse(&format!(
        "[fleet]\njoinTokenFile = \"{}\"\n",
        file.display()
    ));
    let node = world.add("berth-2", config.unwrap()).await;
    // The file comes later than the node.
    std::fs::write(&file, token.to_text().as_bytes()).unwrap();
    let fleet = world.nodes[0].roster().fleet_id();
    eventually("the node has joined", async || {
        node.roster().fleet_id() == fleet
    })
    .await;
    world.agree().await;
    let head = world.nodes[0].roster().head();
    world.restart(1).await.unwrap();
    world.agree().await;
    assert_eq!(world.nodes[0].roster().head(), head);
}

/// The other node may be of a later version, and may have done what it was asked for.
#[test]
fn an_answer_that_nobody_understands_is_no_refusal() {
    let answer = br#"{"answer": "in the words of a later version"}"#;
    let understood = parse::<RosterPage>(200, answer);
    assert!(matches!(understood, Err(CallError::Unanswered(_))));
}

proptest! {
    #[test]
    fn what_another_node_sends_never_panics(
        status in any::<u16>(),
        body in prop::collection::vec(any::<u8>(), 0..300),
        text in ".{0,300}",
    ) {
        let _ = refusal(status, &body);
        let claimed = Problem { status, ..Problem::new(ProblemCode::Forbidden, text.clone()) };
        prop_assert_eq!(refusal(200, &serde_json::to_vec(&claimed).unwrap()).status, 403);
        let _ = parse::<RosterPage>(200, &body);
        let _ = parse::<RosterPage>(status, text.as_bytes());
        let _ = parse_token(&text);
        let _ = parse_token(&format!("berth-invite-{text}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_names_the_request_that_asked_for_it() {
    let world = World::fleet(&["berth-1"]).await;
    let node = &world.nodes[0];
    let permit = node.as_root("fleet.get", &Target::fleet());
    let mut request = request(Method::Delete, "/v1/users/bob", Default::default()).unwrap();
    let target = RequestTarget::Node(node.id());
    let proof = world.sign(&world.laptop(0), &mut request, target, b"", None);
    let by_proof = origin(node.id(), &permit, Some(&proof)).unwrap();
    assert_eq!(by_proof, Origin::Request(proof.to_token().into_bytes()));
}
