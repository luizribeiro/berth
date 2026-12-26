//! One chain on all nodes, whatever some of them do.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use berth_api::{AppendChange, Problem, ProblemCode, RosterHead, RosterQuery};
use berth_auth::{
    KeyDirectory as _, PolicyKind, PolicyObject, PolicySpec, Principal, Signed, SignedPayload,
    Signer as _, SignerId, Target, UserSpec,
};
use berth_fleet_core::{ChainStore, Change, Origin, REPLY_DEADLINE, Removed, RosterOp, Tombstone};
use berth_service::NodeConfig;
use berth_store::Record as _;
use berth_types::{DeviceId, Labels};
use futures_util::future::join_all;
use tokio::time::sleep;

use super::world::{AUTHORITY, DEVICE, TestNode, World, eventually, key, name};
use crate::records::TombstoneRecord;

pub fn put_user(called: &str) -> RosterOp {
    let spec = PolicySpec::User(UserSpec::default());
    let user = PolicyObject::new(name(called), Labels::default(), None, &spec).unwrap();
    RosterOp::PutPolicy(Box::new(user))
}

async fn chain(node: &TestNode) -> ChainStore {
    let permit = node.as_root("roster.get", &Target::fleet());
    let query = RosterQuery::default();
    let page = node.fleet.fleet.roster_page(&permit, query).await.unwrap();
    ChainStore::load(page.genesis, page.changes, page.tombstones, None).unwrap()
}

pub async fn submit(node: &TestNode, op: RosterOp) -> Result<RosterHead, Problem> {
    let permit = node.permit("user.put", &World::alice(), &Target::access(None))?;
    let origin = Origin::local(node.id(), &World::alice()).unwrap();
    node.fleet.fleet.submit(&permit, op, origin).await
}

fn laptop() -> SignerId {
    SignerId::Device(DeviceId::from_digest(&key(DEVICE).public().digest()))
}

pub fn knows(node: &TestNode, user: &str) -> bool {
    node.roster().policy().users.contains_key(&name(user))
}

fn next(node: &TestNode, op: RosterOp, by: u8) -> Signed<Change> {
    let roster = node.roster();
    let change = roster.next(op, node.deps.clock.now(), Origin::Authority);
    Signed::sign(&change, &key(by)).unwrap()
}

/// A change with a field that only a later version knows.
#[derive(serde::Serialize, serde::Deserialize)]
struct Newer(Change, u8);

impl SignedPayload for Newer {
    const DOMAIN: &'static str = Change::DOMAIN;
    const MAX_LEN: usize = Change::MAX_LEN;
}

fn newer(node: &TestNode, by: u8) -> Signed<Change> {
    let next = next(node, put_user("bob"), by).peek_unverified().unwrap();
    let newer = Signed::sign(&Newer(next, 1), &key(by)).unwrap();
    Signed::from_token(&newer.to_token()).unwrap()
}

/// Adds the authority with the key 77.
fn spare() -> RosterOp {
    RosterOp::AddAuthority {
        key: key(77).public(),
        name: name("spare"),
        assurance: berth_fleet_core::Assurance::Hardware,
    }
}

fn is_revoked(node: &TestNode, id: &SignerId) -> bool {
    node.roster().key(id).is_none_or(|key| key.revoked)
}

fn bury(world: &World, what: Removed, by: u8) -> AppendChange {
    let tombstone = Tombstone {
        fleet: world.nodes[0].roster().fleet_id(),
        what,
        at: berth_service::Clock::now(&*world.clock),
    };
    AppendChange::Tombstone(Signed::sign(&tombstone, &key(by)).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_claims_a_fleet_first_has_it() {
    let world = World::new(&["berth-1"]).await;
    let node = &world.nodes[0];
    let info = node.as_root("fleet.get", &Target::fleet());
    assert!(!node.fleet.fleet.info(&info).await.unwrap().claimed);
    let fleet = world.claim(0).await.unwrap();
    assert!(fleet.claimed);
    let keys: Vec<_> = fleet.authorities.iter().map(|by| by.key).collect();
    assert_eq!(keys, [key(AUTHORITY).public()]);
    assert_eq!(world.claim(0).await.unwrap(), fleet);
    let mut other = World::owner();
    other.authority.public_key = key(99).public();
    let permit = node.as_root("fleet.claim", &Target::fleet());
    let refused = node.fleet.fleet.claim(&permit, other).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configuration_claims_a_fleet_once() {
    let mut world = World::new(&[]).await;
    let config = admins(&[("alice", AUTHORITY, DEVICE)]);
    let node = world.add("berth-1", config).await;
    let head = node.roster().head();
    assert!(node.roster().key(&laptop()).is_some());
    world.restart(0).await.unwrap();
    assert_eq!(world.nodes[0].roster().head(), head);
}

fn admins(users: &[(&str, u8, u8)]) -> NodeConfig {
    let user = |(user, authority, laptop): &(&str, u8, u8)| {
        let (authority, laptop) = (key(*authority).public(), key(*laptop).public());
        format!(
            "[fleet.admins.{user}]\nauthority = \"{authority}\"\ndevices = {{ laptop = \"{laptop}\" }}\n"
        )
    };
    NodeConfig::parse(&users.iter().map(user).collect::<String>()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_administrator_can_have_a_laptop() {
    let mut world = World::new(&[]).await;
    // Carol uses the authority of Alice.
    let config = admins(&[("alice", 200, 201), ("bob", 210, 211), ("carol", 200, 221)]);
    world.add("berth-1", config).await;
    world.restart(0).await.unwrap();
    let roster = world.nodes[0].roster();
    assert_eq!(roster.authorities().len(), 2);
    for (user, laptop) in [("alice", 201), ("bob", 211), ("carol", 221)] {
        let id = SignerId::Device(DeviceId::from_digest(&key(laptop).public().digest()));
        assert_eq!(roster.key(&id).unwrap().owner, Some(name(user)));
    }

    let config = admins(&[("alice", 200, 201), ("bob", 210, 201)]);
    let refused = world.try_add("berth-2", config).await.err().unwrap();
    assert!(
        refused.detail.contains("alice") && refused.detail.contains("bob"),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_reaches_every_node() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    submit(&world.nodes[0], put_user("bob")).await.unwrap();
    world.agree().await;
    assert!(world.nodes.iter().all(|node| knows(node, "bob")));
    let elsewhere = submit(&world.nodes[1], put_user("carol")).await;
    let problem = elsewhere.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Misdirected);
    assert_eq!(problem.hint, Some(world.nodes[0].id().to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_authority_can_use_any_node() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let change = AppendChange::Change(next(&world.nodes[1], spare(), AUTHORITY));
    let head = world.nodes[1]
        .fleet
        .fleet
        .append(change.clone(), None)
        .await;
    let head = head.unwrap();
    for node in &world.nodes {
        assert!((node.roster().authorities()).contains_key(&key(77).public()));
        assert_eq!(
            node.fleet.fleet.append(change.clone(), None).await,
            Ok(head)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_node_may_hear_of_the_same_change_at_once() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    for n in 0..8 {
        let add = RosterOp::AddAuthority {
            key: key(70 + n).public(),
            name: name(&format!("spare-{n}")),
            assurance: berth_fleet_core::Assurance::Hardware,
        };
        let change = next(&world.nodes[0], add, AUTHORITY);
        let tell = |node: &Arc<TestNode>| {
            let (fleet, change) = (node.fleet.fleet.clone(), change.clone());
            async move { fleet.append(AppendChange::Change(change), None).await }
        };
        for told in join_all(world.nodes.iter().map(tell)).await {
            assert_eq!(told.unwrap().head, change.digest());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_node_takes_a_change_from_a_stranger() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let head = world.nodes[0].roster().head();
    let remove = || RosterOp::RemoveNode {
        node: world.nodes[1].id(),
    };
    for node in &world.nodes {
        // Neither a stranger, nor a device, nor another node.
        for by in [99, DEVICE, 2] {
            let change = AppendChange::Change(next(node, remove(), by));
            let refused = node.fleet.fleet.append(change, None).await.unwrap_err();
            assert_eq!(refused.status, 403, "{refused:?}");
            let refused = (node.fleet.fleet).append(bury(&world, Removed::Key(laptop()), by), None);
            assert_eq!(refused.await.unwrap_err().status, 403);
        }
        assert_eq!(node.roster().head(), head);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_can_be_revoked_without_the_home_node() {
    let mut world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    world.nodes[0].power_off();
    let revoke = bury(&world, Removed::Key(laptop()), AUTHORITY);
    world.nodes[1]
        .fleet
        .fleet
        .append(revoke, None)
        .await
        .unwrap();
    let is_revoked = |node: &TestNode| is_revoked(node, &laptop());
    assert!(is_revoked(&world.nodes[1]));
    eventually("the third node knows", async || is_revoked(&world.nodes[2])).await;

    let policy = next(&world.nodes[1], put_user("bob"), AUTHORITY);
    let policy = (world.nodes[1].fleet.fleet).append(AppendChange::Change(policy), None);
    let problem = policy.await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::HomeUnreachable, "{problem:?}");

    assert!(!is_revoked(&world.nodes[0]));
    world.restart(0).await.unwrap();
    eventually("the home node wrote it down", async || {
        let roster = world.nodes[0].roster();
        is_revoked(&world.nodes[0]) && roster.pending_burials().is_empty()
    })
    .await;
    world.agree().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_home_that_was_replaced_is_ignored() {
    let mut world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    let old = world.nodes[0].clone();
    let good = old.roster().head().1;
    old.power_off();
    // Signed on time, but the other nodes hear of it later than of the new home.
    submit(&old, put_user("mallory")).await.unwrap();
    let old_chain = chain(&old).await;

    let (new, now) = (world.nodes[1].clone(), world.nodes[1].deps.clock.now());
    let transfer = chain(&new).await.transfer_home(new.id(), good, now);
    let transfer = Signed::sign(&transfer, &key(AUTHORITY)).unwrap();
    let moved = (world.nodes[2].fleet.fleet).append(AppendChange::Change(transfer), None);
    moved.await.unwrap();
    eventually("the new home knows", async || {
        new.roster().home() == new.id()
    })
    .await;
    submit(&new, put_user("bob")).await.unwrap();

    world.restart(0).await.unwrap();
    world.agree().await;
    for node in &world.nodes {
        assert_eq!(node.roster().home(), new.id());
        assert!(knows(node, "bob") && !knows(node, "mallory"));
    }
    // It has the key, so it can go on signing in its own epoch.
    let late = old_chain.roster().next(
        put_user("eve"),
        world.nodes[0].deps.clock.now(),
        Origin::Authority,
    );
    let late = AppendChange::Change(Signed::sign(&late, &key(1)).unwrap());
    for node in &world.nodes {
        assert!(node.fleet.fleet.append(late.clone(), None).await.is_err());
        assert!(!knows(node, "eve"));
    }
}

/// Moves the home and drops everything after the change with the number `good`.
async fn move_home(world: &World, to: usize, tell: usize, good: u64) {
    let (new, node) = (&world.nodes[to], &world.nodes[tell]);
    let transfer = chain(node).await;
    let transfer = transfer.transfer_home(new.id(), good, node.deps.clock.now());
    let transfer = Signed::sign(&transfer, &key(AUTHORITY)).unwrap();
    let moved = (node.fleet.fleet).append(AppendChange::Change(transfer), None);
    moved.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_outlives_an_authority_that_went_with_the_old_home() {
    let mut world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    let good = world.nodes[0].roster().head().1;
    let add = AppendChange::Change(next(&world.nodes[0], spare(), AUTHORITY));
    (world.nodes[0].fleet.fleet.append(add, None))
        .await
        .unwrap();
    world.agree().await;
    world.nodes[2].power_off();
    let token = SignerId::Token(berth_types::TokenId::from_digest(&key(9).public().digest()));
    for (what, by) in [(laptop(), 77), (laptop(), AUTHORITY), (token, 77)] {
        let revoke = bury(&world, Removed::Key(what), by);
        (world.nodes[1].fleet.fleet.append(revoke, None))
            .await
            .unwrap();
    }
    eventually("the old home knows", async || {
        is_revoked(&world.nodes[0], &laptop())
    })
    .await;
    move_home(&world, 1, 1, good).await;
    for node in [1, 0, 2] {
        world.restart(node).await.unwrap();
    }
    world.agree().await;
    for node in &world.nodes {
        assert_eq!(node.roster().home(), world.nodes[1].id());
        assert!(is_revoked(node, &laptop()));
        // Only the authority that is gone wanted this.
        assert_eq!(node.roster().buried(), &[Removed::Key(laptop())].into());
    }
}

/// Its key is good again then, and so is all that it ever signed.
#[tokio::test(flavor = "multi_thread")]
async fn an_authority_that_comes_back_does_not_bring_its_removals() {
    let mut world = World::fleet(&["berth-1"]).await;
    let home = world.nodes[0].clone();
    let append = async |change| home.fleet.fleet.append(change, None).await.unwrap();
    let good = home.roster().head().1;
    append(AppendChange::Change(next(&home, spare(), AUTHORITY))).await;
    append(bury(&world, Removed::Key(laptop()), 77)).await;
    let removed = chain(&home).await.tombstones().next().cloned().unwrap();
    move_home(&world, 0, 0, good).await;
    assert!(!is_revoked(&home, &laptop()));
    append(AppendChange::Change(next(&home, spare(), AUTHORITY))).await;
    let restarted = async |world: &mut World| {
        world.restart(0).await.unwrap();
        is_revoked(&world.nodes[0], &laptop())
    };
    assert!(!restarted(&mut world).await);

    // The disk is full, and berthd cannot note yet that the removal does not count any more.
    move_home(&world, 0, 0, good).await;
    let home = world.nodes[0].clone();
    let append = async |change| home.fleet.fleet.append(change, None).await.unwrap();
    append(AppendChange::Change(next(&home, spare(), AUTHORITY))).await;
    append(bury(&world, Removed::Key(laptop()), 77)).await;
    let in_the_way = home.deps.host.paths().daemon().join("roster.new");
    std::fs::create_dir(&in_the_way).unwrap();
    move_home(&world, 0, 0, good).await;
    std::fs::remove_dir(&in_the_way).unwrap();
    append(AppendChange::Change(next(&home, spare(), AUTHORITY))).await;
    assert!(!restarted(&mut world).await);

    // berthd stopped before it could forget the removal.
    move_home(&world, 0, 0, good).await;
    let put = move |tx: &mut berth_store::Tx<'_>| {
        let tombstone = removed.clone();
        tx.put(&TombstoneRecord { tombstone }, berth_store::Expect::Absent)
            .map(drop)
    };
    world.nodes[0].deps.store.write(put).await.unwrap();
    assert!(!restarted(&mut world).await);
    let add = AppendChange::Change(next(&world.nodes[0], spare(), AUTHORITY));
    (world.nodes[0].fleet.fleet.append(add, None))
        .await
        .unwrap();
    assert!(!restarted(&mut world).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_can_join_after_an_authority_went_with_the_old_home() {
    let mut world = World::fleet(&["berth-1", "berth-2"]).await;
    let good = world.nodes[0].roster().head().1;
    let home = world.nodes[0].fleet.fleet.clone();
    let add = AppendChange::Change(next(&world.nodes[0], spare(), AUTHORITY));
    home.append(add, None).await.unwrap();
    let revoke = bury(&world, Removed::Key(laptop()), 77);
    home.append(revoke, None).await.unwrap();
    // The first node stays the home, so that the invites of the tests work.
    move_home(&world, 0, 0, good).await;
    world.add("berth-3", NodeConfig::default()).await;
    world.join(2).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn what_nobody_with_authority_signed_costs_little() {
    let world = World::fleet(&["berth-1"]).await;
    let home = &world.nodes[0];
    for n in 0..100 {
        submit(home, put_user(&format!("user-{n}"))).await.unwrap();
    }
    let chain = chain(home).await;
    let good = home.roster().head().1 - 1;
    let junk = chain.transfer_home(home.id(), good, home.deps.clock.now());
    let junk = AppendChange::Change(Signed::sign(&junk, &key(99)).unwrap());
    let started = Instant::now();
    let refused = home.fleet.fleet.append(junk, None).await.unwrap_err();
    let took = started.elapsed();
    assert_eq!(refused.code, ProblemCode::Forbidden);
    let started = Instant::now();
    let changes = chain.changes().to_vec();
    ChainStore::load(chain.genesis().clone(), changes, [], None).unwrap();
    let all = started.elapsed();
    assert!(took < all / 4, "{took:?}, and the whole chain {all:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_authority_with_a_wrong_clock_dates_no_change() {
    let mut world = World::fleet(&["berth-1", "berth-2"]).await;
    let home = world.nodes[0].clone();
    let now = home.deps.clock.now();
    let (roster, chain) = (home.roster(), chain(&home).await);
    let good = roster.head().1;
    let late = now.after(berth_types::Millis(2 * 24 * 3600 * 1000));
    let added = roster.next(spare(), late, Origin::Authority);
    let moved = chain.transfer_home(home.id(), good, late);
    for change in [added, moved] {
        let change = AppendChange::Change(Signed::sign(&change, &key(AUTHORITY)).unwrap());
        for node in &world.nodes {
            let refused = node.fleet.fleet.append(change.clone(), None).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.code, ProblemCode::Unprocessable, "{refused:?}");
            assert!(refused.hint.unwrap().contains("clock"));
        }
    }
    // Every invite that is open now would have ended by that date.
    world.add("berth-3", NodeConfig::default()).await;
    world.join(2).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_that_disagree_about_the_home_do_not_pass_a_change_back_and_forth() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let good = world.nodes[0].roster().head().1;
    // As a node of an older version, which cannot read what it is sent.
    for node in &world.nodes {
        *node.silent_at.lock().unwrap() = Some("/v1/node/roster");
    }
    move_home(&world, 1, 0, good).await;
    assert_eq!(world.nodes[0].roster().home(), world.nodes[1].id());
    assert_eq!(world.nodes[1].roster().home(), world.nodes[0].id());
    let add = AppendChange::Change(next(&world.nodes[0], spare(), AUTHORITY));
    let refused = world.nodes[0].fleet.fleet.append(add, None).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Misdirected, "{refused:?}");
    assert_eq!(refused.hint, Some(world.nodes[0].id().to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_one_of_two_new_homes_is_the_home() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    world.nodes[0].power_off();
    let node = &world.nodes[1];
    let (chain, now) = (chain(node).await, node.deps.clock.now());
    let good = node.roster().head().1;
    let mut transfers = [1, 2].map(|at: usize| {
        let transfer = chain.transfer_home(world.nodes[at].id(), good, now);
        Signed::sign(&transfer, &key(AUTHORITY)).unwrap()
    });
    transfers.sort_by_key(Signed::digest);
    let [wins, loses] = transfers;
    let append = |change: &Signed<Change>| {
        let change = AppendChange::Change(change.clone());
        node.fleet.fleet.append(change, None)
    };
    append(&wins).await.unwrap();
    let refused = append(&loses).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict, "{refused:?}");
    assert_eq!(append(&wins).await.unwrap().head, wins.digest());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_that_it_cannot_read_a_change() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let (home, node) = (&world.nodes[0], &world.nodes[1]);
    let hear = async |last: Signed<Change>, known: &[Signed<Change>]| {
        let (epoch, seq, _) = home.roster().head();
        let sync = berth_api::RosterSync {
            head: RosterHead {
                epoch,
                seq: seq + 1,
                head: last.digest(),
            },
            changes: [known, &[last]].concat(),
            tombstones: Vec::new(),
        };
        let from = Principal::Node { node: home.id() };
        let permit = node.permit("noderpc.roster", &from, &node.node_target(node.id()));
        let fleet = &node.fleet.fleet;
        fleet.answer_roster(&permit.unwrap(), sync).await.unwrap();
        let own = fleet.nodes(&World::alice(), true).await.unwrap();
        own[0].status.outdated
    };
    let newer = |by| newer(home, by);
    assert!(!hear(newer(2), &[]).await, "a stranger says nothing");
    for whole in [false, true] {
        let chain = chain(node).await;
        let known = if whole { chain.changes() } else { &[] };
        assert!(hear(newer(1), known).await);
        // Once there is something that it can read, it is up to date again.
        submit(home, put_user("carol")).await.unwrap();
        submit(
            home,
            RosterOp::DeletePolicy {
                kind: PolicyKind::User,
                name: name("carol"),
            },
        )
        .await
        .unwrap();
        world.agree().await;
        let own = node.fleet.fleet.nodes(&World::alice(), true).await.unwrap();
        assert!(!own[0].status.outdated);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_missed_a_change_hears_of_it_soon() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let (home, other) = (&world.nodes[0], &world.nodes[1]);
    other.power_off();
    submit(home, put_user("bob")).await.unwrap();
    // Long enough for the change to be sent and not to arrive.
    sleep(Duration::from_millis(200)).await;
    let back = Instant::now();
    other.power_on();
    eventually("the change arrives", async || knows(other, "bob")).await;
    assert!(back.elapsed() < Duration::from_secs(15));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_can_ask_for_the_latest_changes() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    let [home, other, third] = [0, 1, 2].map(|at| &world.nodes[at]);
    let catch_up = async |node: &TestNode| {
        let caught_up = node.fleet.fleet.catch_up().await;
        caught_up.map_err(|problem| problem.code)
    };
    assert_eq!(catch_up(home).await, Ok(()));
    other.power_off();
    submit(home, put_user("bob")).await.unwrap();
    assert_eq!(
        catch_up(other).await,
        Err(ProblemCode::HomeUnreachable),
        "without power"
    );
    other.power_on();
    assert_eq!(catch_up(other).await, Ok(()));
    assert!(knows(other, "bob"));

    *home.newer.lock().unwrap() = Some(newer(home, 1));
    assert_eq!(
        catch_up(other).await,
        Err(ProblemCode::HomeUnreachable),
        "a change of a later version"
    );
    *home.newer.lock().unwrap() = None;

    *home.silent_at.lock().unwrap() = Some("/v1/node/roster");
    let asked = Instant::now();
    assert_eq!(catch_up(other).await, Err(ProblemCode::HomeUnreachable));
    assert!(asked.elapsed() < Duration::from_millis(REPLY_DEADLINE.0));
    *home.silent_at.lock().unwrap() = None;

    // The old home is the only one that the third node knows, and says who the new one is.
    third.power_off();
    let transfer = chain(other).await.transfer_home(
        other.id(),
        other.roster().head().1,
        other.deps.clock.now(),
    );
    let transfer = Signed::sign(&transfer, &key(AUTHORITY)).unwrap();
    (home
        .fleet
        .fleet
        .append(AppendChange::Change(transfer), None))
    .await
    .unwrap();
    eventually("the new home knows", async || {
        other.roster().home() == other.id()
    })
    .await;
    submit(other, put_user("carol")).await.unwrap();
    third.power_on();
    assert_eq!(catch_up(third).await, Ok(()));
    assert_eq!(third.roster().home(), other.id());
    assert!(knows(third, "carol"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_was_a_member_for_a_moment_hears_that_it_is_out() {
    let mut world = World::new(&[]).await;
    // It would find out by itself if it could call the home.
    world.starts_slowly = true;
    let home = world.add("berth-1", NodeConfig::default()).await;
    let gone = world.add("berth-2", NodeConfig::default()).await;
    world.claim(0).await.unwrap();
    world.join(1).await.unwrap();
    let permit = home.as_root("node.delete", &home.node_target(gone.id()));
    (home.fleet.fleet)
        .remove_node(&permit, Default::default())
        .await
        .unwrap();
    assert!(gone.roster().node(&gone.id()).is_some());
    home.can_dial();
    eventually("the node knows that it is out", async || {
        gone.roster().node(&gone.id()).is_none()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_node_has_no_access() {
    let world = World::fleet(&["berth-1", "berth-2", "berth-3"]).await;
    let gone = world.nodes[2].clone();
    let target = world.nodes[0].node_target(gone.id());
    let permit = world.nodes[0].as_root("node.delete", &target);
    (world.nodes[0].fleet.fleet)
        .remove_node(&permit, Default::default())
        .await
        .unwrap();
    eventually("all nodes know", async || {
        let is_gone = |node: &std::sync::Arc<TestNode>| node.roster().node(&gone.id()).is_none();
        world.nodes.iter().all(is_gone)
    })
    .await;
    let as_node = Principal::Node { node: gone.id() };
    for node in &world.nodes[..2] {
        let refused = node.permit("noderpc.roster", &as_node, &node.node_target(node.id()));
        assert_eq!(refused.unwrap_err().status, 403);
        let roster = node.roster();
        assert!(
            roster
                .key(&SignerId::Node(gone.id()))
                .is_none_or(|key| key.revoked)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_home_cannot_go_and_a_dead_one_can() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let home = world.nodes[0].id();
    let remove = next(
        &world.nodes[0],
        RosterOp::RemoveNode { node: home },
        AUTHORITY,
    );
    let refused = (world.nodes[0].fleet.fleet).append(AppendChange::Change(remove), None);
    assert_eq!(refused.await.unwrap_err().code, ProblemCode::Conflict);
    world.nodes[0].power_off();
    let other = &world.nodes[1].fleet.fleet;
    (other.append(bury(&world, Removed::Node(home), AUTHORITY), None))
        .await
        .unwrap();
    let refused = submit(&world.nodes[1], put_user("bob")).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::HomeUnreachable);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_copy_of_the_database_is_refused() {
    let mut world = World::fleet(&["berth-1"]).await;
    submit(&world.nodes[0], put_user("bob")).await.unwrap();
    let file = world.nodes[0]
        .deps
        .host
        .paths()
        .daemon()
        .join("roster.head");
    let mut high: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let seq = high["seq"].as_u64().unwrap();
    assert_eq!(seq, world.nodes[0].roster().head().1);
    high["seq"] = (seq + 1).into();
    std::fs::write(&file, high.to_string()).unwrap();
    let refused = world.restart(0).await.unwrap_err();
    assert!(refused.detail.contains("restore"), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_copy_of_the_database_does_not_undo_a_revocation() {
    let mut world = World::fleet(&["berth-1", "berth-2"]).await;
    // Nobody else can tell the node what it has forgotten.
    world.nodes[0].power_off();
    let revoke = bury(&world, Removed::Key(laptop()), AUTHORITY);
    world.nodes[1]
        .fleet
        .fleet
        .append(revoke, None)
        .await
        .unwrap();
    world.restart(1).await.unwrap();
    let store = world.nodes[1].deps.store.clone();
    let forget = store.write(|tx| {
        let tombstones = tx.list::<TombstoneRecord>()?;
        tombstones.iter().try_for_each(|row| {
            tx.delete::<TombstoneRecord>(&row.record.key(), berth_store::Expect::Any)
        })
    });
    forget.await.unwrap();
    let refused = world.restart(1).await.unwrap_err();
    assert!(refused.detail.contains("restore"), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_changes_nothing() {
    let world = World::fleet(&["berth-1", "berth-2"]).await;
    let before = world.nodes[0].roster();
    submit(&world.nodes[0], put_user("bob")).await.unwrap();
    world.agree().await;
    let now = world.nodes[0].deps.clock.now();
    let fork = before.next(put_user("eve"), now, Origin::Authority);
    let sync = berth_api::RosterSync {
        head: RosterHead {
            epoch: fork.epoch,
            seq: fork.seq,
            head: before.head().2,
        },
        changes: vec![Signed::sign(&fork, &key(1)).unwrap()],
        tombstones: Vec::new(),
    };
    let node = &world.nodes[1];
    let home = Principal::Node {
        node: world.nodes[0].id(),
    };
    let permit = node.permit("noderpc.roster", &home, &node.node_target(node.id()));
    let page = node.fleet.fleet.answer_roster(&permit.unwrap(), sync).await;
    // The other one gets everything, because the two have nothing in common that both can name.
    assert_eq!(page.unwrap().changes.len() as u64, node.roster().head().1);
    assert!(knows(node, "bob") && !knows(node, "eve"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_chain_says_who_asked() {
    let world = World::fleet(&["berth-1"]).await;
    submit(&world.nodes[0], put_user("bob")).await.unwrap();
    let chain = chain(&world.nodes[0]).await;
    let last = chain.changes().last().unwrap().peek_unverified().unwrap();
    let me = world.nodes[0].id();
    assert!(matches!(last.origin, Origin::Local { node, .. } if node == me));
}
