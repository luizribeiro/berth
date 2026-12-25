//! What a client makes of the roster.

use std::collections::BTreeSet;

use berth_api::RosterPage;
use berth_auth::{Signed, Signer};
use berth_client::verify_roster;
use berth_fleet_core::{
    Assurance, Genesis, NodeRecord, Origin, RelayRecord, Removed, Roster, RosterOp, Tombstone,
};
use berth_types::{Arch, InviteId, Labels, UnixMillis};

use crate::fleet::{name, node, node_key};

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
