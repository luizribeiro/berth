//! What a client makes of the roster.

use std::collections::BTreeSet;

use berth_api::{NoBody, NoPath, NoQuery, ProblemCode, RosterPage, ops::WHOAMI_GET};
use berth_auth::{NodeRef, Signed, Signer};
use berth_client::{Client, ConnectOptions, ContextStore, verify_roster};
use berth_fleet_core::{
    Assurance, Genesis, NodeRecord, Origin, RelayRecord, Removed, Roster, RosterOp, Tombstone,
};
use berth_types::{Arch, Epoch, InviteId, Labels, UnixMillis};

use crate::{
    fleet::{Fleet, addr, name, node, node_key, ok, problem},
    objects::code,
};

/// A fleet of one node named `attic`, whose home node has set `relays` relays since.
fn page(relays: u8) -> RosterPage {
    let key = node_key(1);
    let genesis = Genesis {
        salt: [0; 16],
        created: UnixMillis(0),
        authority: key.public(),
        assurance: Assurance::Software,
        home: NodeRecord {
            id: node(1),
            name: name("attic"),
            sign_key: key.public(),
            transport_key: [1; 32],
            arch: Arch::X86_64,
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
            addrs: vec!["192.0.2.7:7000".parse().unwrap()],
            joined: UnixMillis(0),
        },
    };
    let genesis = Signed::sign(&genesis, &key).unwrap();
    let mut roster = Roster::genesis(&genesis).unwrap();
    let changes = (0..relays)
        .map(|n| {
            let relay = RelayRecord {
                name: name(&format!("relay-{n}")),
                url: format!("https://relay-{n}.example"),
                host_hints: Vec::new(),
                node: None,
                disabled: false,
            };
            let change = roster.next(RosterOp::SetRelay(relay), UnixMillis(0), Origin::Authority);
            let change = Signed::sign(&change, &key).unwrap();
            roster.apply(&change).unwrap();
            change
        })
        .collect();
    let (epoch, seq, head) = roster.head();
    RosterPage {
        genesis,
        changes,
        tombstones: Vec::new(),
        epoch,
        seq,
        head,
    }
}

#[tokio::test]
async fn a_node_can_be_chosen_by_its_name() {
    let page = page(0);
    let mut fleet = Fleet::default();
    fleet.id = verify_roster(None, page.clone())
        .unwrap()
        .roster()
        .fleet_id();
    fleet.start(1, |_| problem(ProblemCode::NotImplemented));
    fleet.start(2, move |_| ok(&page));
    let client = fleet.client([2, 1]);
    let chosen = client.at(&NodeRef::Name(name("attic"))).await.unwrap();
    assert_eq!(chosen.options().node, Some(node(1)));
    assert_eq!(client.options().node, None);
    let asked = chosen
        .call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody)
        .await;
    assert_eq!(code(&asked.unwrap_err()), Some(ProblemCode::NotImplemented));
    let nodes: Vec<_> = fleet.trace().into_iter().map(|(node, _)| node).collect();
    assert_eq!(nodes, [node(2), node(1)]);

    let missing = client.at(&NodeRef::Name(name("cellar"))).await;
    let error = missing.err().unwrap();
    assert_eq!(code(&error), Some(ProblemCode::NotFound));
}

#[tokio::test]
async fn the_roster_comes_from_the_node_that_was_chosen() {
    let mut fleet = Fleet::default();
    let (old, new) = (page(0), page(1));
    let chain = verify_roster(None, new.clone()).unwrap();
    fleet.id = chain.roster().fleet_id();
    fleet.start(2, move |_| ok(&old));
    fleet.start(1, move |_| ok(&new));
    // Its address is in the roster of the other node only.
    let client = fleet.client([2]);
    let chosen = client.at(&NodeRef::Id(node(1))).await.unwrap();
    let relays = async |client: &Client| client.roster().await.unwrap().relays().count();
    assert_eq!(relays(&chosen).await, 1);
    assert_eq!(relays(&client).await, 0);
}

#[tokio::test]
async fn an_older_roster_than_the_last_one_is_refused() {
    let mut fleet = Fleet::default();
    let page = page(1);
    let chain = verify_roster(None, page.clone()).unwrap();
    let (epoch, seq, _) = chain.roster().head();
    fleet.id = chain.roster().fleet_id();
    fleet.start(1, move |_| ok(&page));
    let client = fleet.client([1]);
    client.since(Some((epoch, seq))).roster().await.unwrap();
    let error = client.since(Some((epoch, seq + 1))).roster().await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("has seen change 2"), "{error}");
}

#[tokio::test]
async fn a_socket_leads_to_one_node() {
    let fleet = Fleet::default();
    let dialer = std::sync::Arc::new(fleet.transport.clone());
    let client = Client::with_channel(dialer, addr(1), ConnectOptions::default());
    assert!(client.at(&NodeRef::Id(node(2))).await.is_err());
}

#[test]
fn a_removal_outlives_the_authority_that_signed_it() {
    let mut page = page(0);
    let chain = verify_roster(None, page.clone()).unwrap();
    let mut roster = chain.roster().clone();
    let tombstone = Tombstone {
        fleet: roster.fleet_id(),
        what: Removed::Invite(InviteId::new([7; 16])),
        at: UnixMillis(0),
    };
    page.tombstones
        .push(Signed::sign(&tombstone, &node_key(1)).unwrap());
    let mut change = |op, by| {
        let change = roster.next(op, UnixMillis(0), Origin::Authority);
        let change = Signed::sign(&change, &node_key(by)).unwrap();
        roster.apply(&change).unwrap();
        page.changes.push(change);
    };
    let successor = RosterOp::AddAuthority {
        key: node_key(2).public(),
        name: name("spare"),
        assurance: Assurance::Hardware,
    };
    change(successor, 1);
    let key = node_key(1).public();
    change(RosterOp::RemoveAuthority { key }, 2);

    let chain = verify_roster(None, page).unwrap();
    assert!(chain.roster().buried().contains(&tombstone.what));
}

#[test]
fn a_way_that_only_this_device_knows_survives_a_refresh() {
    let chain = verify_roster(None, page(0)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = ContextStore::new(dir.path());
    let mut context = Fleet::default().context([1]);
    context.fleet = chain.roster().fleet_id();
    store.put(&context).unwrap();
    let forwarded = "127.0.0.1:40000".parse().unwrap();
    for _ in 0..2 {
        let name = &context.name;
        store.add_addresses(name, node(1), &[forwarded]).unwrap();
    }
    store.refresh(&context.name, chain.roster()).unwrap();
    let nodes = store.get(&context.name).unwrap().nodes;
    let public = "192.0.2.7:7000".parse().unwrap();
    assert_eq!(nodes[0].direct, [public, forwarded]);
}

#[test]
fn a_context_takes_over_newer_rosters_only() {
    let roster = |relays| verify_roster(None, page(relays)).unwrap().roster().clone();
    let dir = tempfile::tempdir().unwrap();
    let store = ContextStore::new(dir.path());
    let mut context = Fleet::default().context([3]);
    context.fleet = roster(0).fleet_id();
    store.put(&context).unwrap();

    assert_eq!(store.seen(&context.name).unwrap(), None);
    store.refresh(&context.name, &roster(2)).unwrap();
    assert_eq!(store.seen(&context.name).unwrap(), Some((Epoch(0), 2)));
    let after = store.get(&context.name).unwrap();
    assert_eq!(after.relays.len(), 2);
    assert_eq!(after.nodes[0].node, node(1));
    assert_eq!(after.authorities, [node_key(1).public()]);

    let error = store.refresh(&context.name, &roster(1)).unwrap_err();
    assert!(error.to_string().contains("has seen change 2"), "{error}");
    assert_eq!(store.get(&context.name).unwrap(), after);

    context.fleet = crate::fleet::FLEET;
    store.put(&context).unwrap();
    assert!(store.refresh(&context.name, &roster(2)).is_err());
}

/// The node that is asked for the address may be the one that lags behind.
#[tokio::test]
async fn an_older_roster_gives_no_address_either() {
    let mut fleet = Fleet::default();
    let old = page(0);
    fleet.id = verify_roster(None, old.clone())
        .unwrap()
        .roster()
        .fleet_id();
    fleet.start(2, move |_| ok(&old));
    fleet.start(1, |_| ok(&serde_json::json!({})));
    let client = fleet.client([2]);
    let chosen = client.at(&NodeRef::Id(node(1))).await.unwrap();
    let chosen = chosen.since(Some((Epoch(0), 2)));
    let asked = chosen
        .call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody)
        .await;
    let error = asked.map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("has seen change 2"), "{error}");
}
