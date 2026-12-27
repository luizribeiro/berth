//! An authority against a fleet in which a node lies, is behind, or is gone.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use berth_api::{AppendChange, ProblemCode, RosterHead, RosterPage, ops};
use berth_auth::{NodeRef, Signed, Signer, SoftwareKey};
use berth_client::{Client, ClientError, ConnectOptions};
use berth_fleet_core::{
    Assurance, ChainStore, Change, Genesis, KeyEvidence, NodeRecord, Origin, RelayRecord, Removed,
    RosterOp, Tombstone, follow,
};
use berth_types::{Arch, Labels, NodeId, UnixMillis};

use crate::fleet::{Answer, Fleet, Seen, name, node, node_key, ok, problem};

const ROOT: u8 = 100;
/// The home node, which is stolen in most tests.
const ATTIC: u8 = 1;
const CELLAR: u8 = 2;
const BARN: u8 = 3;
const SOON: Duration = Duration::from_secs(5);

fn record(n: u8, text: &str) -> NodeRecord {
    NodeRecord {
        id: node(n),
        name: name(text),
        sign_key: node_key(n).public(),
        transport_key: [n; 32],
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: BTreeSet::new(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: UnixMillis(0),
    }
}

fn change(chain: &ChainStore, op: RosterOp, by: &SoftwareKey) -> Signed<Change> {
    let change = chain.roster().next(op, UnixMillis(0), Origin::Authority);
    Signed::sign(&change, by).unwrap()
}

fn relay(text: &str) -> RosterOp {
    RosterOp::SetRelay {
        relay: RelayRecord {
            name: name(text),
            url: format!("https://{text}.example"),
            host_hints: Vec::new(),
            node: None,
            disabled: false,
        },
        managed_by: None,
    }
}

fn authority(n: u8, text: &str) -> RosterOp {
    RosterOp::AddAuthority {
        key: node_key(n).public(),
        name: name(text),
        assurance: Assurance::Software,
    }
}

/// A fleet of three nodes whose home is the attic, and whose authority is somewhere else.
fn chain() -> ChainStore {
    let genesis = Genesis {
        salt: [0; 16],
        created: UnixMillis(0),
        authority: node_key(ATTIC).public(),
        assurance: Assurance::Software,
        home: record(ATTIC, "attic"),
    };
    let genesis = Signed::sign(&genesis, &node_key(ATTIC)).unwrap();
    let mut chain = ChainStore::new(genesis).unwrap();
    let add = |(n, text)| RosterOp::AddNode {
        record: record(n, text),
        evidence: KeyEvidence::HomeAuthority,
    };
    let key = node_key(ATTIC).public();
    let nodes = [(CELLAR, "cellar"), (BARN, "barn")].map(add);
    let claim = [authority(ROOT, "root"), RosterOp::RemoveAuthority { key }];
    for op in nodes.into_iter().chain(claim) {
        chain.append(change(&chain, op, &node_key(ATTIC))).unwrap();
    }
    chain
}

/// What a node has stored.
#[derive(Clone)]
struct Member(Arc<Mutex<ChainStore>>);

impl Member {
    fn new(chain: ChainStore) -> Self {
        Self(Arc::new(Mutex::new(chain)))
    }

    fn chain(&self) -> ChainStore {
        self.0.lock().unwrap().clone()
    }

    /// The home node adds a change.
    fn push(&self, op: RosterOp) {
        let mut chain = self.0.lock().unwrap();
        let change = change(&chain, op, &node_key(ATTIC));
        chain.append(change).unwrap();
    }

    fn page(&self) -> Answer {
        let chain = self.0.lock().unwrap();
        let (epoch, seq, head) = chain.roster().head();
        ok(&RosterPage {
            genesis: chain.genesis().clone(),
            changes: chain.changes().to_vec(),
            tombstones: chain.tombstones().cloned().collect(),
            epoch,
            seq,
            head,
        })
    }

    fn answer(&self, seen: &Seen) -> Answer {
        if seen.path != ops::ROSTER_APPEND.spec.path {
            return self.page();
        }
        let mut chain = self.0.lock().unwrap();
        let taken = match serde_json::from_slice(&seen.body).unwrap() {
            AppendChange::Change(change) => match follow(&chain, &[change]) {
                Ok(followed) if followed.added == 1 => {
                    *chain = followed.chain;
                    true
                }
                _ => false,
            },
            AppendChange::Tombstone(tombstone) => chain.bury(tombstone).is_ok(),
        };
        if !taken {
            return problem(ProblemCode::Conflict);
        }
        ok(&head(&chain))
    }

    /// Says yes to everything, shows it to whoever asks, and tells nobody else.
    fn start(&self, fleet: &Fleet, n: u8) {
        let member = self.clone();
        fleet.start(n, move |seen| member.answer(seen));
    }
}

fn head(chain: &ChainStore) -> RosterHead {
    let (epoch, seq, head) = chain.roster().head();
    RosterHead { epoch, seq, head }
}

fn fleet() -> Fleet {
    let mut fleet = Fleet::default();
    fleet.id = chain().roster().fleet_id();
    fleet
}

/// Knows the attic first, as a device does that set up its fleet there.
fn client(fleet: &Fleet) -> Client {
    fleet.client([ATTIC, CELLAR, BARN])
}

fn transfer(chain: &ChainStore, to: NodeId) -> Signed<Change> {
    let (_, seq, _) = chain.roster().head();
    let transfer = chain.transfer_home(to, seq, UnixMillis(0));
    Signed::sign(&transfer, &node_key(ROOT)).unwrap()
}

#[tokio::test]
async fn a_new_home_hears_of_it_even_if_the_old_one_keeps_it_to_itself() {
    let fleet = fleet();
    let [attic, cellar, barn] = [(); 3].map(|()| Member::new(chain()));
    for (member, n) in [(&attic, ATTIC), (&cellar, CELLAR), (&barn, BARN)] {
        member.start(&fleet, n);
    }
    let client = client(&fleet);
    let survey = client.survey().await.unwrap();
    assert_eq!(survey.answered.len(), 3);
    let transfer = transfer(&survey.chain, node(CELLAR));
    let record = [AppendChange::Change(transfer.clone())];

    // One node alone, which is all that the others would hear of it.
    client.append(&record[0]).await.unwrap();
    assert_eq!(cellar.chain().roster().home(), node(ATTIC));
    let limit = Duration::from_millis(300);
    let unheard = client.settled(node(CELLAR), &transfer, limit).await;
    assert!(matches!(unheard, Err(ClientError::Timeout)), "{unheard:?}");

    let told = client.tell(&survey, None, &record).await.unwrap();
    assert!(told.accepted.contains(&node(CELLAR)), "{told:?}");
    let settled = client.settled(node(CELLAR), &transfer, SOON).await.unwrap();
    assert_eq!(settled.roster().home(), node(CELLAR));
    for member in [&cellar, &barn] {
        assert_eq!(member.chain().roster().home(), node(CELLAR));
    }
}

#[tokio::test]
async fn the_node_that_is_removed_does_not_hear_of_it_first() {
    let fleet = fleet();
    let [attic, cellar] = [(); 2].map(|()| Member::new(chain()));
    attic.start(&fleet, ATTIC);
    cellar.start(&fleet, CELLAR);
    let client = client(&fleet);
    let survey = client.survey().await.unwrap();
    let silent: Vec<_> = survey.silent.iter().map(|(node, _)| *node).collect();
    assert_eq!(silent, [node(BARN)]);
    let what = Removed::Node(node(ATTIC));
    let tombstone = Tombstone {
        fleet: fleet.id,
        what,
        at: UnixMillis(0),
    };
    let tombstone = Signed::sign(&tombstone, &node_key(ROOT)).unwrap();
    let record = [AppendChange::Tombstone(tombstone)];
    let told = client.tell(&survey, Some(node(ATTIC)), &record).await;
    assert_eq!(told.unwrap().accepted, [node(CELLAR)]);
    assert!(cellar.chain().roster().buried().contains(&what));
    assert!(!attic.chain().roster().buried().contains(&what));

    fleet.transport.disconnect(&node(CELLAR));
    let survey = client.survey().await.unwrap();
    let told = client.tell(&survey, Some(node(ATTIC)), &record).await;
    let error = told.unwrap_err().to_string();
    assert!(error.contains("no other node answers"), "{error}");
}

#[tokio::test]
async fn a_node_that_is_behind_does_not_hide_what_the_others_know() {
    let fleet = fleet();
    let (attic, cellar) = (Member::new(chain()), Member::new(chain()));
    attic.start(&fleet, ATTIC);
    cellar.push(relay("revocation"));
    cellar.push(relay("another"));
    cellar.start(&fleet, CELLAR);
    let client = client(&fleet);
    // The first answer is the old one.
    let first = client.chain().await.unwrap();
    assert_eq!(head(&first), head(&attic.chain()));
    let survey = client.survey().await.unwrap();
    assert_eq!(head(&survey.chain), head(&cellar.chain()));

    let (epoch, seq, _) = cellar.chain().roster().head();
    fleet.transport.disconnect(&node(CELLAR));
    let survey = client.since(Some((epoch, seq))).survey().await;
    let error = survey.unwrap_err().to_string();
    let seen = format!("has seen change {seq}");
    assert!(error.contains(&seen), "{error}");
}

/// Since then the barn takes only VMs that name it, and it is the only one that answers.
#[tokio::test]
async fn an_old_roster_lets_no_node_answer_for_the_others() {
    let fleet = fleet();
    let barn = Member::new(chain());
    barn.start(&fleet, BARN);
    let (epoch, seq, _) = barn.chain().roster().head();
    let mut context = fleet.context([ATTIC, CELLAR, BARN]);
    context.members[usize::from(BARN) - 1].explicit_only = true;
    let client = fleet.client_of(context, ConnectOptions::default());
    let client = client.since(Some((epoch, seq + 1)));
    client.survey().await.unwrap_err();
    let before = fleet.seen().len();
    let error = client.chain().await.err().unwrap();
    assert!(matches!(error, ClientError::Dial(_)), "{error}");
    assert_eq!((before, fleet.seen().len()), (1, 1));
}

#[tokio::test]
async fn nodes_that_joined_later_are_asked_as_well() {
    let fleet = fleet();
    let (attic, barn) = (Member::new(chain()), Member::new(chain()));
    barn.push(relay("home"));
    attic.start(&fleet, ATTIC);
    barn.start(&fleet, BARN);
    let survey = fleet.client([ATTIC]).survey().await.unwrap();
    assert_eq!(survey.answered, [node(ATTIC), node(BARN)]);
    assert_eq!(head(&survey.chain), head(&barn.chain()));
}

#[tokio::test]
async fn a_home_with_two_stories_is_noticed() {
    let fleet = fleet();
    let (attic, cellar) = (Member::new(chain()), Member::new(chain()));
    attic.push(relay("for-the-thief"));
    cellar.push(relay("for-the-others"));
    attic.start(&fleet, ATTIC);
    cellar.start(&fleet, CELLAR);
    let disputed = client(&fleet).survey().await;
    assert!(
        matches!(disputed, Err(ClientError::Disputed(..))),
        "{disputed:?}"
    );
    // The person decides whose word counts, and still everybody hears of the result.
    let options = ConnectOptions {
        node: Some(node(CELLAR)),
        ..ConnectOptions::default()
    };
    let believing = fleet.client_with([ATTIC, CELLAR], options);
    let survey = believing.survey().await.unwrap();
    assert_eq!(head(&survey.chain), head(&cellar.chain()));
    assert_eq!(survey.answered, [node(ATTIC), node(CELLAR)]);
}

#[tokio::test]
async fn what_a_removed_home_signs_later_is_not_followed() {
    let fleet = fleet();
    let (attic, cellar) = (Member::new(chain()), Member::new(chain()));
    let tombstone = Tombstone {
        fleet: fleet.id,
        what: Removed::Node(node(ATTIC)),
        at: UnixMillis(0),
    };
    let tombstone = Signed::sign(&tombstone, &node_key(ROOT)).unwrap();
    cellar.0.lock().unwrap().bury(tombstone).unwrap();
    attic.push(relay("for-the-thief"));
    attic.start(&fleet, ATTIC);
    cellar.start(&fleet, CELLAR);
    for order in [[ATTIC, CELLAR], [CELLAR, ATTIC]] {
        let survey = fleet.client(order).survey().await.unwrap();
        assert_eq!(head(&survey.chain), head(&cellar.chain()));
        assert!(survey.chain.roster().home_is_gone());
    }
}

#[tokio::test]
async fn a_yes_that_does_not_account_for_the_change_is_an_error() {
    let fleet = fleet();
    let before = chain();
    let mut other = before.clone();
    let other_change = change(&other, authority(8, "other"), &node_key(ROOT));
    other.append(other_change).unwrap();
    let signed = AppendChange::Change(change(&before, authority(9, "spare"), &node_key(ROOT)));
    fleet.start_with(ATTIC, [&before, &other].map(|chain| ok(&head(chain))));
    let client = client(&fleet);
    for _ in 0..2 {
        let error = client.append(&signed).await.unwrap_err();
        assert!(matches!(error, ClientError::Reply(_)), "{error}");
    }
}

#[tokio::test]
async fn on_a_socket_there_is_nobody_else_to_ask() {
    let fleet = fleet();
    let attic = Member::new(chain());
    attic.start(&fleet, ATTIC);
    let dialer = Arc::new(fleet.transport.clone());
    let address = crate::fleet::addr(ATTIC);
    let client = Client::with_channel(dialer, address, ConnectOptions::default());
    let survey = client.survey().await.unwrap();
    let transfer = transfer(&survey.chain, node(CELLAR));
    let record = [AppendChange::Change(transfer.clone())];
    client.tell(&survey, None, &record).await.unwrap();
    let settled = client.settled(node(CELLAR), &transfer, SOON).await.unwrap();
    assert_eq!(settled.roster().home(), node(CELLAR));
    assert!(client.at(&NodeRef::Id(node(CELLAR))).await.is_err());
}
