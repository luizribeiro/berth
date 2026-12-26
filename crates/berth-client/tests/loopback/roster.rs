//! What a client makes of the roster.

use std::collections::BTreeSet;

use berth_api::{
    CreateVm, NoBody, NoPath, NoQuery, ProblemCode, RosterPage,
    ops::{VM_CREATE, WHOAMI_GET},
};
use berth_auth::{NodeRef, RequestTarget, Signed, Signer};
use berth_client::{Client, ConnectOptions, ContextStore, verify_roster};
use berth_fleet_core::{
    Assurance, Genesis, KeyEvidence, NodeRecord, Origin, RelayRecord, Removed, Roster, RosterOp,
    Tombstone,
};
use berth_types::{Arch, Epoch, InviteId, Labels, Name, UnixMillis};

use crate::{
    fleet::{Fleet, addr, member, name, node, node_key, ok, problem, status},
    objects::{code, created, plan, vm_id},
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
            let op = RosterOp::SetRelay {
                relay,
                managed_by: None,
            };
            let change = roster.next(op, UnixMillis(0), Origin::Authority);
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

/// The node takes only VMs that name it since this device last looked, or has just joined.
#[tokio::test]
async fn a_plan_is_judged_by_the_newest_roster() {
    let mut page = page(0);
    let chain = verify_roster(None, page.clone()).unwrap();
    let mut roster = chain.roster().clone();
    let mut change = |op| {
        let change = roster.next(op, UnixMillis(0), Origin::Authority);
        let change = Signed::sign(&change, &node_key(1)).unwrap();
        roster.apply(&change).unwrap();
        page.changes.push(change);
    };
    change(RosterOp::AddNode {
        record: member(2),
        evidence: KeyEvidence::HomeAuthority,
    });
    change(RosterOp::AddNode {
        record: NodeRecord {
            explicit_only: true,
            ..member(3)
        },
        evidence: KeyEvidence::HomeAuthority,
    });
    let mut fleet = Fleet::default();
    fleet.id = roster.fleet_id();
    for n in [1, 3] {
        let page = page.clone();
        fleet.start(n, move |seen| match seen.path.as_str() {
            "/v1/placement/plan" => ok(&plan([2, 3])),
            "/v1/vms" => status(202, &created(vm_id(1), node(2))),
            _ => ok(&page),
        });
    }
    let mut context = fleet.context([3, 1]);
    context.members.remove(1);
    let client = fleet.client_of(context, ConnectOptions::default());
    let create = CreateVm {
        id: None,
        name: name("web"),
        project: Name::default_project(),
        labels: Labels::default(),
        spec: Default::default(),
        pins: Default::default(),
    };
    for _ in 0..2 {
        let made = client.call(&VM_CREATE, NoPath {}, NoQuery {}, create.clone());
        made.await.unwrap();
    }
    let allowed: Vec<_> = (fleet.seen().iter())
        .filter_map(|seen| match seen.target() {
            RequestTarget::Place { via, nodes } => Some((*via, nodes.clone())),
            _ => None,
        })
        .collect();
    // The first plan came from a node that this device still trusted with it.
    let by = |n| (node(n), vec![node(2)]);
    assert_eq!(allowed, [by(3), by(1)]);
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
    assert_eq!((after.home, after.members.len()), (Some(node(1)), 1));

    let error = store.refresh(&context.name, &roster(1)).unwrap_err();
    assert!(error.to_string().contains("has seen change 2"), "{error}");
    assert_eq!(store.get(&context.name).unwrap(), after);

    context.fleet = crate::fleet::FLEET;
    store.put(&context).unwrap();
    assert!(store.refresh(&context.name, &roster(2)).is_err());
}

/// A stolen node shows the same changes and says nothing about its removal.
#[test]
fn a_removed_node_does_not_come_back_into_a_context() {
    let mut page = page(0);
    let record = NodeRecord {
        id: node(2),
        name: name("stolen"),
        sign_key: node_key(2).public(),
        transport_key: [2; 32],
        ..page.genesis.peek_unverified().unwrap().home
    };
    let chain = verify_roster(None, page.clone()).unwrap();
    let evidence = KeyEvidence::HomeAuthority;
    let joined = RosterOp::AddNode { record, evidence };
    let change = (chain.roster()).next(joined, UnixMillis(0), Origin::Authority);
    page.changes
        .push(Signed::sign(&change, &node_key(1)).unwrap());
    let mut chain = verify_roster(None, page).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = ContextStore::new(dir.path());
    let mut context = Fleet::default().context([1]);
    context.fleet = chain.roster().fleet_id();
    store.put(&context).unwrap();
    let nodes = || {
        let context = store.get(&context.name).unwrap();
        let nodes: BTreeSet<_> = context.nodes.iter().map(|node| node.node).collect();
        let members = context.members.iter().map(|member| member.id);
        assert_eq!(nodes, members.collect());
        nodes
    };
    let without = chain.roster().clone();
    store.refresh(&context.name, &without).unwrap();
    assert_eq!(nodes(), BTreeSet::from([node(1), node(2)]));

    let tombstone = Tombstone {
        fleet: context.fleet,
        what: Removed::Node(node(2)),
        at: UnixMillis(0),
    };
    let tombstone = Signed::sign(&tombstone, &node_key(1)).unwrap();
    chain.bury(tombstone).unwrap();
    for roster in [chain.roster(), &without] {
        store.refresh(&context.name, roster).unwrap();
        assert_eq!(nodes(), BTreeSet::from([node(1)]));
    }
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
