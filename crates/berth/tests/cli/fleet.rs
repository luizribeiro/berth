//! The keys of a fleet, against a home node that keeps a real chain and checks every signature.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

use berth_api::{ClaimFleet, CreateInvite, Fleet, Invite, InviteState, InviteSummary, RosterPage};
use berth_auth::{PolicyObject, PolicySpec, PublicKey, Signed, Signer, SoftwareKey, UserSpec};
use berth_fleet_core::{
    Assurance, ChainStore, Genesis, InviteToken, KeyEvidence, KeyGrant, KeyOwner, NodeRecord,
    Origin, RosterOp,
};
use berth_transport_iroh::endpoint_key;
use berth_types::{Arch, Labels, Name, NodeId, UnixMillis};
use serde_json::{Value, json};

use crate::{
    replies::everything,
    server::{Answer, Node, Seen, ok, status},
};

pub const HOME: u8 = 1;
const CELLAR: u8 = 2;

fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

fn name(text: &str) -> Name {
    text.parse().unwrap()
}

fn node_id(n: u8) -> NodeId {
    NodeId::from_digest(&key(n).public().digest())
}

fn record(n: u8, text: &str, address: Option<&str>) -> NodeRecord {
    NodeRecord {
        id: node_id(n),
        name: name(text),
        sign_key: key(n).public(),
        transport_key: endpoint_key(&[n; 32]),
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: BTreeSet::new(),
        explicit_only: false,
        addrs: address
            .iter()
            .map(|address| address.parse().unwrap())
            .collect(),
        joined: UnixMillis(0),
    }
}

/// A fleet of two nodes that nobody has claimed.
pub struct Home {
    pub chain: Mutex<ChainStore>,
}

impl Home {
    pub fn new(address: Option<&str>) -> Arc<Self> {
        let genesis = Genesis {
            salt: [0; 16],
            created: UnixMillis(0),
            authority: key(HOME).public(),
            assurance: Assurance::Software,
            home: record(HOME, "attic", address),
        };
        let genesis = Signed::sign(&genesis, &key(HOME)).unwrap();
        let home = Self {
            chain: Mutex::new(ChainStore::new(genesis).unwrap()),
        };
        home.push(RosterOp::AddNode {
            record: record(CELLAR, "cellar", None),
            evidence: KeyEvidence::HomeAuthority,
        });
        Arc::new(home)
    }

    /// Adds a change as the home node.
    fn push(&self, op: RosterOp) {
        let mut chain = self.chain.lock().unwrap();
        let last = chain.changes().last();
        let at = last.map_or(UnixMillis(0), |last| last.peek_unverified().unwrap().at);
        let change = chain.roster().next(op, at, Origin::Authority);
        let change = Signed::sign(&change, &key(HOME)).unwrap();
        chain.append(change).unwrap();
    }

    fn put_user(&self, user: &Name) {
        let spec = PolicySpec::User(UserSpec::default());
        let object = PolicyObject::new(user.clone(), Labels::default(), None, &spec).unwrap();
        self.push(RosterOp::PutPolicy(Box::new(object)));
    }

    fn add_device(&self, user: &Name, device: Name, key: PublicKey) {
        self.push(RosterOp::AddKey {
            key: KeyGrant {
                name: device,
                key,
                owner: KeyOwner::Device { user: user.clone() },
                assurance: Assurance::Software,
                roles_ceiling: None,
                not_after: None,
            },
            evidence: KeyEvidence::HomeAuthority,
        });
    }

    fn claim(&self, claim: ClaimFleet) {
        self.put_user(&claim.user);
        // Two things of the same name, and one device that is only of this name.
        for (n, device) in [(50, "cellar"), (51, "phone")] {
            self.add_device(&claim.user, name(device), key(n).public());
        }
        self.add_device(&claim.user, claim.device.name, claim.device.public_key);
        self.push(RosterOp::AddAuthority {
            key: claim.authority.public_key,
            name: claim.authority.name,
            assurance: claim.authority.assurance,
        });
        let key = key(HOME).public();
        self.push(RosterOp::RemoveAuthority { key });
    }

    pub fn fleet(&self) -> Fleet {
        let chain = self.chain.lock().unwrap();
        let roster = chain.roster();
        let (epoch, seq, head) = roster.head();
        let authorities = roster.authorities().iter();
        Fleet {
            id: roster.fleet_id(),
            node: node_id(HOME),
            home: roster.home(),
            claimed: !roster.authorities().contains_key(&key(HOME).public()),
            authorities: authorities
                .map(|(key, authority)| berth_api::AuthorityInfo {
                    name: authority.name.clone(),
                    key: *key,
                    assurance: authority.assurance,
                })
                .collect(),
            epoch,
            seq,
            head,
        }
    }

    fn page(&self) -> RosterPage {
        let chain = self.chain.lock().unwrap();
        let (epoch, seq, head) = chain.roster().head();
        RosterPage {
            genesis: chain.genesis().clone(),
            changes: chain.changes().to_vec(),
            tombstones: chain.tombstones().cloned().collect(),
            epoch,
            seq,
            head,
        }
    }

    pub fn answer(&self, seen: &Seen) -> Answer {
        match seen.op.id {
            "fleet.get" => ok(&self.fleet()),
            "fleet.claim" => {
                self.claim(serde_json::from_slice(&seen.body).unwrap());
                ok(&self.fleet())
            }
            "roster.get" => ok(&self.page()),
            "invite.create" => {
                let invite: CreateInvite = serde_json::from_slice(&seen.body).unwrap();
                let grant = invite.invite.peek_unverified().unwrap();
                let summary = InviteSummary::Unknown;
                let invite = Invite {
                    id: grant.id,
                    kind: summary,
                    not_after: grant.not_after,
                    state: InviteState::Open,
                };
                status(201, &invite)
            }
            "fleet.join" => ok(&self.fleet()),
            _ => everything(seen),
        }
    }

    pub fn start(self: &Arc<Self>) -> Node {
        let home = self.clone();
        Node::start(move |seen| home.answer(seen))
    }
}

pub const INIT: &[&str] = &["fleet", "init", "--user", "ana", "--device", "laptop"];

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_makes_two_keys_and_says_to_move_the_first() {
    let home = Home::new(None);
    let node = home.start();
    let output = node.berth(&[&["-o", "json"], INIT].concat()).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let done: Value = serde_json::from_slice(&output.stdout).unwrap();
    let files = [&done["authority"], &done["device"]].map(|key| key["file"].as_str().unwrap());
    assert_ne!(files[0], files[1]);
    for file in files {
        let mode = fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{file}");
    }
    assert!(
        stderr.contains("Move the authority key offline now"),
        "{stderr}"
    );
    assert!(
        stderr.contains(files[0]) && !stderr.contains(files[1]),
        "{stderr}"
    );
    // Nobody could reach this node with the context, so it is not in use.
    assert_eq!(done["current"], false);
    let contexts = node.json(&["context", "list"]).await;
    assert_eq!(contexts["items"][0]["name"], "home", "{contexts}");

    let fleet = node.ok(&["fleet", "status"]).await;
    assert!(fleet.contains("software root key"), "{fleet}");

    // Repeating a command that may have been cut off finishes it, and does not claim twice.
    fs::remove_file(node.path("config/berth/contexts/home.toml")).unwrap();
    node.ok(INIT).await;
    let claims = node
        .seen()
        .iter()
        .filter(|seen| seen.op.id == "fleet.claim")
        .count();
    assert_eq!(claims, 1);

    // The key does not belong to somebody else only because the command says so.
    let context = node.path("config/berth/contexts/home.toml");
    fs::remove_file(&context).unwrap();
    let error = node.fails(&["fleet", "init", "--user", "eva"], 1).await;
    assert!(error.contains("this device of the user eva"), "{error}");
    assert!(!context.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fleet_has_one_first_administrator() {
    let home = Home::new(None);
    home.start().ok(INIT).await;
    let stranger = home.start();
    let args = ["fleet", "init", "--user", "eva"];
    let error = stranger.fails(&args, 1).await;
    assert!(
        error.contains("berth fleet invite device --user eva"),
        "{error}"
    );
    assert!(!stranger.path("config/berth").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_names_the_home_and_is_signed() {
    let node = Home::new(None).start();
    node.ok(INIT).await;
    let args = ["fleet", "invite", "device", "--user", "ana"];
    let error = node.fails(&args, 1).await;
    assert!(error.contains("no address"), "{error}");

    let home = Home::new(Some("192.0.2.1:7000"));
    let node = home.start();
    node.ok(INIT).await;
    let token = node.ok(&args).await;
    let token: InviteToken = token.trim().parse().unwrap();
    assert_eq!(token.home.node, node_id(HOME));
    assert_eq!(token.home.direct, ["192.0.2.1:7000".parse().unwrap()]);
    let grant = token.grant.peek_unverified().unwrap();
    let one_time = SoftwareKey::from_secret(token.secret.expose()).unwrap();
    assert_eq!(grant.key, one_time.public());
    let authorities = home.fleet().authorities;
    token.grant.verify(&authorities[0].key).unwrap();
    // The server learns of the invite, and never of its secret.
    let sent = node.last("invite.create").json();
    assert_eq!(sent.as_object().unwrap().len(), 1);

    // A node that lands in a fleet can run any VM, so only an authority invites one.
    fs::remove_file(node.path(&format!("config/berth/keys/authority-{}.pem", grant.fleet)))
        .unwrap();
    let error = node.fails(&["fleet", "invite", "node"], 2).await;
    assert!(error.contains("--authority-key"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_joins_with_an_invite() {
    let home = Home::new(Some("192.0.2.1:7000"));
    let node = home.start();
    node.ok(INIT).await;
    let invite = node.ok(&["fleet", "invite", "node"]).await;
    let invite = invite.trim();
    let joined = node
        .json(&["fleet", "join", invite, "--name", "barn"])
        .await;
    assert_eq!(joined["id"], home.fleet().id.to_string());
    let sent = json!({ "invite": invite, "name": "barn" });
    assert_eq!(node.last("fleet.join").json(), sent);

    // An invite is a secret, so it does not have to be an argument.
    let output = node.berth_with(&["fleet", "join", "-"], invite.as_bytes());
    let output = output.await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let sent = json!({ "invite": invite, "name": null });
    assert_eq!(node.last("fleet.join").json(), sent);

    let before = node.seen().len();
    let damaged = ["fleet", "join", "berth-invite-damaged"];
    node.fails(&damaged, 2).await;
    assert_eq!(node.seen().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_context_is_chosen_by_its_name() {
    let node = Home::new(None).start();
    node.ok(INIT).await;
    let used = node.json(&["context", "use", "home"]).await;
    assert_eq!(
        (&used["name"], &used["current"]),
        (&json!("home"), &json!(true))
    );
    let contexts = node.json(&["context", "list"]).await;
    assert_eq!(contexts["items"][0]["current"], true);
    node.fails(&["context", "use", "nobody"], 4).await;
    let shown = node.json(&["context", "show"]).await;
    assert_eq!(shown["name"], "home");
}
