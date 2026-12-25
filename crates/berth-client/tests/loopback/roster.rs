//! What a client makes of the roster.

use std::collections::BTreeSet;

use berth_api::{NoBody, NoPath, NoQuery, ProblemCode, RosterPage, ops::WHOAMI_GET};
use berth_auth::{NodeRef, Signed, Signer};
use berth_client::{Client, ConnectOptions, verify_roster};
use berth_fleet_core::{
    Assurance, Genesis, NodeRecord, Origin, RelayRecord, Removed, Roster, RosterOp, Tombstone,
};
use berth_types::{Arch, InviteId, Labels, UnixMillis};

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
