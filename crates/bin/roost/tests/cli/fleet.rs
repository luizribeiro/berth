//! The keys of a fleet, against a home node that keeps a real chain and checks every signature.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use roost_api::{
    AcceptInvite, AppendChange, ClaimFleet, CreateInvite, Fleet, Invite, InviteState,
    InviteSummary, Problem, ProblemCode, RosterHead, RosterPage,
};
use roost_auth::{
    PolicyKind, PolicyObject, PolicySpec, ProjectSpec, PublicKey, Signed, Signer, SignerId,
    SoftwareKey, UserSpec,
};
use roost_fleet_core::{
    Assurance, ChainStore, Genesis, InviteKind, InviteToken, KeyEvidence, KeyGrant, KeyOwner,
    NodeRecord, Origin, Removed, RosterOp, follow,
};
use roost_transport_iroh::endpoint_key;
use roost_types::{Arch, Generation, InviteId, Labels, Name, NodeId, UniqueName, UnixMillis};
use serde_json::{Value, json};

use crate::{
    replies::everything,
    server::{Answer, Node, Seen, ok, problem, status},
};

pub const HOME: u8 = 1;
const CELLAR: u8 = 2;

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn node_id(n: u8) -> NodeId {
    NodeId::from_digest(&key(n).public().digest())
}

pub fn record(n: u8, text: &str, address: Option<&str>) -> NodeRecord {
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
    /// Whether it refuses what an authority signed.
    pub refuses: AtomicBool,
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
            refuses: false.into(),
        };
        home.push(RosterOp::AddNode {
            record: record(CELLAR, "cellar", None),
            evidence: KeyEvidence::HomeAuthority,
        });
        Arc::new(home)
    }

    /// Adds a change as the home node.
    pub fn push(&self, op: RosterOp) {
        let mut chain = self.chain.lock().unwrap();
        let last = chain.changes().last();
        let at = last.map_or(UnixMillis(0), |last| last.peek_unverified().unwrap().at);
        let change = chain.roster().next(op, at, Origin::Authority);
        let change = Signed::sign(&change, &key(HOME)).unwrap();
        chain.append(change).unwrap();
    }

    fn put(&self, called: &Name, spec: &PolicySpec) {
        let object = PolicyObject::new(called.clone(), Labels::default(), None, spec).unwrap();
        self.push(RosterOp::PutPolicy(Box::new(object)));
    }

    fn put_user(&self, user: &Name) {
        self.put(user, &PolicySpec::User(UserSpec::default()));
    }

    pub fn unique(&self, user: &Name) -> UniqueName {
        let chain = self.chain.lock().unwrap();
        let user = chain.roster().policy().unique(PolicyKind::User, user);
        user.unwrap()
    }

    fn add_device(&self, user: &Name, device: Name, key: PublicKey) {
        self.push(RosterOp::AddKey {
            key: KeyGrant {
                name: device,
                key,
                owner: KeyOwner::Device {
                    user: self.unique(user),
                },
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
                .map(|(key, authority)| roost_api::AuthorityInfo {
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

    pub fn page(&self) -> RosterPage {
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

    fn append(&self, change: AppendChange) -> Answer {
        let mut chain = self.chain.lock().unwrap();
        let result = match change {
            AppendChange::Change(change) => {
                let next = change.peek_unverified().unwrap();
                if matches!(next.op, RosterOp::TransferHome { .. }) {
                    let followed = follow(&chain, &[change]).unwrap();
                    *chain = followed.chain;
                    followed.stopped.map_or(Ok(()), Err)
                } else {
                    chain.append(change)
                }
            }
            AppendChange::Tombstone(tombstone) => chain.bury(tombstone).map(drop),
        };
        if let Err(error) = result {
            let problem = Problem::new(ProblemCode::Invalid, error.to_string());
            return status(problem.status, &problem);
        }
        let (epoch, seq, head) = chain.roster().head();
        ok(&RosterHead { epoch, seq, head })
    }

    pub fn answer(&self, seen: &Seen) -> Answer {
        match seen.op.id {
            "fleet.get" => ok(&self.fleet()),
            "fleet.claim" => {
                self.claim(serde_json::from_slice(&seen.body).unwrap());
                ok(&self.fleet())
            }
            "invite.accept" => {
                let body: AcceptInvite = serde_json::from_slice(&seen.body).unwrap();
                let grant = body.invite.peek_unverified().unwrap();
                let accept = body.accept.verify(&grant.key).unwrap().into_inner();
                let InviteKind::Device {
                    user,
                    roles_ceiling,
                } = grant.kind
                else {
                    panic!("not for a device")
                };
                self.push(RosterOp::AddKey {
                    key: KeyGrant {
                        name: accept.name,
                        key: accept.sign_key,
                        owner: KeyOwner::Device { user },
                        assurance: Assurance::Software,
                        roles_ceiling,
                        not_after: None,
                    },
                    evidence: KeyEvidence::Invite {
                        invite: body.invite,
                        accept: body.accept,
                    },
                });
                ok(&self.page())
            }
            "roster.get" => ok(&self.page()),
            "roster.append" if self.refuses.load(Relaxed) => problem(ProblemCode::Forbidden),
            "roster.append" => self.append(serde_json::from_slice(&seen.body).unwrap()),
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
            "key.revoke" => {
                let key = seen.path.split('/').nth_back(1).unwrap();
                ok(&json!({ "changed": true, "object": { "key": key } }))
            }
            "fleet.join" => ok(&self.fleet()),
            "token.get" | "device.get" => problem(ProblemCode::NotFound),
            _ => everything(seen),
        }
    }

    pub fn start(self: &Arc<Self>) -> Node {
        let home = self.clone();
        Node::start(move |seen| home.answer(seen))
    }

    fn is_buried(&self, what: &Removed) -> bool {
        self.chain.lock().unwrap().roster().buried().contains(what)
    }
}

pub fn device_id(n: u8) -> SignerId {
    use roost_types::DeviceId;
    SignerId::Device(DeviceId::from_digest(&key(n).public().digest()))
}

pub const INIT: &[&str] = &["fleet", "init", "--user", "ana", "--device", "laptop"];

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_makes_two_keys_and_says_to_move_the_first() {
    let home = Home::new(None);
    let node = home.start();
    let output = node.roost(&[&["-o", "json"], INIT].concat()).await;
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
    fs::remove_file(node.path("config/roost/contexts/home.toml")).unwrap();
    node.ok(INIT).await;
    let claims = node
        .seen()
        .iter()
        .filter(|seen| seen.op.id == "fleet.claim")
        .count();
    assert_eq!(claims, 1);

    // The key does not belong to somebody else only because the command says so.
    let context = node.path("config/roost/contexts/home.toml");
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
        error.contains("roost fleet invite device --user eva"),
        "{error}"
    );
    assert!(!stranger.path("config/roost").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_names_the_home_and_is_signed() {
    let node = Home::new(None).start();
    let args = ["fleet", "invite", "device"];
    let error = node.fails(&args, 2).await;
    assert!(error.contains("--user"), "{error}");
    node.ok(INIT).await;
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

    let ana = home.unique(&name("ana"));
    assert!(matches!(grant.kind, InviteKind::Device { user, .. } if user == ana));

    // Whoever comes to have the name later must not be the one who was invited.
    let error = node
        .fails(&["fleet", "invite", "device", "--user", "ben"], 4)
        .await;
    assert!(error.contains("no user ben yet"), "{error}");
    let ceiling = ["--ceiling", "auditor"];
    let error = node.fails(&[&args[..], &ceiling].concat(), 4).await;
    assert!(error.contains("no role auditor yet"), "{error}");

    // A node that lands in a fleet can run any VM, so only an authority invites one.
    fs::remove_file(node.path(&format!("config/roost/keys/authority-{}.pem", grant.fleet)))
        .unwrap();
    let error = node.fails(&["fleet", "invite", "node"], 2).await;
    assert!(error.contains("--authority-key"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_device_is_revoked_without_the_home_node() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let error = node.fails(&["fleet", "revoke", "cellar"], 2).await;
    assert!(error.contains("several things"), "{error}");
    node.fails(&["fleet", "revoke", "nobody"], 4).await;

    let printed = node.json(&["fleet", "revoke", "phone", "--print"]).await;
    assert!(!home.is_buried(&Removed::Key(device_id(51))));
    let printed: AppendChange = serde_json::from_value(printed).unwrap();
    assert!(matches!(printed, AppendChange::Tombstone(_)));
    let revoked = node.json(&["fleet", "revoke", "phone"]).await;
    assert_eq!(revoked["refused"], json!([]));
    assert!(home.is_buried(&Removed::Key(device_id(51))));
    let target = node_id(CELLAR).to_string();
    node.ok(&["fleet", "revoke", &target]).await;
    assert!(home.is_buried(&Removed::Node(node_id(CELLAR))));

    // One letter is wrong, or the id is of another fleet.
    for unknown in [node_id(99).to_string(), device_id(99).to_string()] {
        let error = node.fails(&["fleet", "revoke", &unknown], 4).await;
        assert!(error.contains("no node that answers knows"), "{error}");
    }
    // Unless it is the key of an approval that nobody has used.
    let approved = device_id(99).to_string();
    node.ok(&["fleet", "revoke", &approved, "--unused"]).await;
    assert!(home.is_buried(&Removed::Key(device_id(99))));
    let invite = InviteId::new([9; 16]);
    let output = node.roost(&["fleet", "revoke", &invite.to_string()]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("cannot tell whether"), "{stderr}");
    assert!(home.is_buried(&Removed::Invite(invite)));

    // Without the authority key the home node decides, and for keys only.
    let fleet = home.fleet().id;
    let authority = node.path(&format!("config/roost/keys/authority-{fleet}.pem"));
    let offline = node.path("usb-stick.pem");
    fs::rename(&authority, &offline).unwrap();
    let laptop = node.json(&["fleet", "revoke", "laptop"]).await;
    let revoked = node.last("key.revoke").path;
    assert!(
        revoked.contains(laptop["revoked"].as_str().unwrap()),
        "{revoked}"
    );
    node.fails(&["fleet", "revoke", "attic"], 2).await;
    let offline = offline.to_str().unwrap();
    let args = ["fleet", "revoke", "attic", "--authority-key", offline];
    let output = node.roost(&args).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("another node has heard of it"), "{stderr}");
    assert!(home.is_buried(&Removed::Node(node_id(HOME))));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_a_stolen_device_let_in_is_named() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let grant = KeyGrant {
        name: name("tablet"),
        key: key(60).public(),
        owner: KeyOwner::Device {
            user: home.unique(&name("ana")),
        },
        assurance: Assurance::Software,
        roles_ceiling: None,
        not_after: None,
    };
    let binding = roost_fleet_core::KeyBinding {
        fleet: home.fleet().id,
        grant: grant.clone(),
        after: Generation(0),
        not_after: None,
    };
    let binding = Signed::sign(&binding, &key(51)).unwrap();
    home.push(RosterOp::AddKey {
        key: grant,
        evidence: KeyEvidence::Binding(binding),
    });
    let tablet = Removed::Key(device_id(60));

    let output = node.roost(&["fleet", "revoke", "phone"]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("still work: tablet") && stderr.contains("--with-approved"),
        "{stderr}"
    );
    assert!(!home.is_buried(&tablet));
    // As the hint says.
    let phone = device_id(51).to_string();
    let args = ["fleet", "revoke", &phone, "--with-approved"];
    let revoked = node.json(&args).await;
    assert_eq!(revoked["alsoRevoked"][0]["name"], "tablet");
    assert_eq!(revoked["stillWork"], json!([]));
    assert!(home.is_buried(&tablet));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_authority_is_replaced_and_its_removals_stay() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    node.ok(&["fleet", "revoke", "phone"]).await;
    let spare = node.path("spare.pem");
    let spare = spare.to_str().unwrap();
    let args = ["fleet", "authority", "add", "spare", "--key-file", spare];
    let printed = node.json(&[&args[..], &["--print"]].concat()).await;
    serde_json::from_value::<AppendChange>(printed).unwrap();
    assert_eq!(home.fleet().authorities.len(), 1);
    node.ok(&args).await;
    node.fails(&args, 1).await;
    let nobody = ["fleet", "authority", "remove", "nobody"];
    node.fails(&nobody, 4).await;

    let args = [
        "fleet",
        "authority",
        "remove",
        "root",
        "--authority-key",
        spare,
    ];
    node.json(&args).await;
    let authorities = home.fleet().authorities;
    assert_eq!(authorities.len(), 1);
    assert_eq!(authorities[0].name, name("spare"));
    // In the chain, where also a node finds it that missed the tombstone.
    let changes = home.page().changes;
    let revoked = RosterOp::RevokeKey { id: device_id(51) };
    let is_in_chain = |change: &Signed<_>| {
        let change: roost_fleet_core::Change = change.peek_unverified().unwrap();
        change.op == revoked
    };
    assert!(changes.iter().any(is_in_chain));
    // The last one stays, because nobody could decide anything after it.
    let args = [
        "fleet",
        "authority",
        "remove",
        "spare",
        "--authority-key",
        spare,
    ];
    node.fails(&args, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_home_drops_what_the_thief_did_and_keeps_the_removals() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let project = PolicySpec::Project(ProjectSpec::default());
    home.put(&name("lab"), &project);
    let good = home.fleet().seq;
    home.put_user(&name("mallory"));
    home.put(&name("lab"), &project);
    home.put(&name("yard"), &project);
    home.push(RosterOp::RevokeKey { id: device_id(51) });
    let after = good.to_string();
    let args = ["fleet", "home", "set", "cellar", "--after", &after];

    let output = node.roost(&[&args[..], &["--dry-run"]].concat()).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("set the user mallory"), "{stderr}");
    assert!(stderr.contains("(stays in force)"), "{stderr}");
    let lost = "projects are gone with the changes: yard;";
    assert!(stderr.contains(lost), "{stderr}");
    assert!(
        stderr.contains("only the node behind this socket"),
        "{stderr}"
    );
    // Dropping changes is not something to do by accident.
    let error = node.fails(&args, 2).await;
    assert!(error.contains("--yes"), "{error}");
    assert_eq!(home.fleet().home, node_id(HOME));

    let moved = node.json(&[&args[..], &["--yes"]].concat()).await;
    assert_eq!(moved["dropped"].as_array().unwrap().len(), 4);
    assert_eq!(moved["head"]["seq"], good + 1);
    let fleet = home.fleet();
    assert_eq!(fleet.home, node_id(CELLAR));
    assert!(home.is_buried(&Removed::Key(device_id(51))));
    let page = home.page();
    let chain = ChainStore::load(page.genesis, page.changes, page.tombstones, None).unwrap();
    assert!(!chain.roster().policy().users.contains_key(&name("mallory")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_home_keeps_the_removals_of_an_authority_that_it_drops() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let good = home.fleet().seq;
    let spare = node.path("spare.pem");
    let spare = spare.to_str().unwrap();
    let add = ["fleet", "authority", "add", "spare", "--key-file", spare];
    node.ok(&add).await;
    let revoke = ["fleet", "revoke", "phone", "--authority-key", spare];
    node.ok(&revoke).await;

    let after = good.to_string();
    let set = ["fleet", "home", "set", "cellar", "--after", &after, "--yes"];
    // The removal is in no change, so nothing else would show that it is undone.
    let forget = [&set[..], &["--forget-removals", "--dry-run"]].concat();
    let forget = node.roost(&forget).await;
    let stderr = String::from_utf8(forget.stderr).unwrap();
    let phone = device_id(51).to_string();
    assert!(
        stderr.contains(&phone) && stderr.contains("(is undone)"),
        "{stderr}"
    );

    let before = home.chain.lock().unwrap().clone();
    let moved = node.json(&set).await;
    assert_eq!(
        moved["orphaned"],
        json!([{ "removed": phone, "removalKept": true }])
    );
    assert_eq!(home.fleet().authorities.len(), 1);
    assert!(home.is_buried(&Removed::Key(device_id(51))));

    *home.chain.lock().unwrap() = before;
    let moved = node
        .json(&[&set[..], &["--forget-removals"]].concat())
        .await;
    assert_eq!(moved["orphaned"][0]["removalKept"], false);
    assert!(!home.is_buried(&Removed::Key(device_id(51))));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_thief_a_new_home_keeps_every_change() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let before = home.fleet().seq;
    node.ok(&["fleet", "home", "set", "cellar"]).await;
    let fleet = home.fleet();
    assert_eq!((fleet.home, fleet.seq), (node_id(CELLAR), before + 1));
    node.fails(&["fleet", "home", "set", "nobody"], 4).await;
    let too_far = ["fleet", "home", "set", "attic", "--after", "99"];
    node.fails(&too_far, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_approved_before_it_is_sent() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let file = node.path("ci.pem");
    let args = [
        "access",
        "token",
        "create",
        "ci",
        "--key-file",
        file.to_str().unwrap(),
    ];
    let args = [&args[..], &["--owner", "ana", "--role", "/=viewer"]].concat();
    node.json(&args).await;
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let sent = node.last("token.put").json();
    let binding: Signed<roost_fleet_core::KeyBinding> =
        serde_json::from_value(sent["binding"].clone()).unwrap();
    let authority = home.fleet().authorities[0].key;
    let binding = binding.verify(&authority).unwrap().into_inner();
    let user = home.unique(&name("ana"));
    assert_eq!(binding.grant.owner, KeyOwner::Token { user });
    assert_eq!(sent["spec"]["publicKey"], binding.grant.key.to_string());

    let args = ["access", "device", "create", "tablet", "--user", "ben"];
    let key = binding.grant.key.to_string();
    let args = [&args[..], &["--public-key", &key]].concat();
    for print in [&[][..], &["--print-binding"]] {
        let error = node.fails(&[&args[..], print].concat(), 4).await;
        assert!(error.contains("no user ben yet"), "{error}");
    }
    let args = [&args[..4], &["--user", "ana", "--public-key", &key]].concat();
    node.json(&args).await;
    let sent = node.last("device.put").json();
    assert_eq!(sent["spec"]["publicKey"], key);
    assert!(!sent["binding"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn something_new_gets_the_labels_that_were_said() {
    let home = Home::new(None);
    let node = Node::start(move |seen| match seen.op.id {
        "grant.get" => problem(ProblemCode::NotFound),
        _ => home.answer(seen),
    });
    node.ok(INIT).await;
    let file = node.path("ci.pem");
    let file = file.to_str().unwrap();
    let public = key(77).public().to_string();
    let token = ["access", "token", "create", "ci", "--owner", "ana"];
    let device = ["access", "device", "create", "tablet", "--user", "ana"];
    for (args, op) in [
        (
            &[&token[..], &["--key-file", file]].concat()[..],
            "token.put",
        ),
        (
            &[&device[..], &["--public-key", &public]].concat(),
            "device.put",
        ),
        (&["grant", "create", "lab", "--max-vms", "1"], "grant.put"),
    ] {
        node.ok(&[args, &["--label", "site=attic"]].concat()).await;
        let labels = &node.last(op).json()["labels"];
        assert_eq!(*labels, json!({ "site": "attic" }), "{op}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_exists_is_not_replaced() {
    let home = Home::new(None);
    let chain = home.clone();
    let node = Node::start(move |seen| match seen.op.id {
        "token.get" | "device.get" => everything(seen),
        _ => chain.answer(seen),
    });
    node.ok(INIT).await;
    let file = node.path("new.pem");
    let key = file.to_str().unwrap();
    let public = self::key(77).public().to_string();
    let token = ["access", "token", "create", "ci", "--key-file", key];
    let device = [
        "access",
        "device",
        "create",
        "laptop",
        "--public-key",
        &public,
    ];
    for args in [
        &[&token[..], &["--owner", "ana", "--role", "/=viewer"]].concat(),
        &[&device[..], &["--user", "ana"]].concat(),
    ] {
        let error = node.fails(args, 1).await;
        assert!(error.contains("there already is a"), "{error}");
    }
    assert!(!file.exists());
    let puts = node.seen().into_iter();
    let puts = puts.filter(|seen| ["token.put", "device.put"].contains(&seen.op.id));
    assert_eq!(puts.count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_of_a_token_does_not_replace_another() {
    let node = Home::new(None).start();
    node.ok(INIT).await;
    let context = node.path("config/roost/contexts/home.toml");
    let before = fs::read(&context).unwrap();
    let file = node.path("ci.pem");
    let args = ["access", "token", "create", "ci", "--owner", "ana"];
    let key = ["--key-file", file.to_str().unwrap()];
    let args = [&args[..], &key, &["--save-context", "home"]].concat();
    let error = node.fails(&args, 2).await;
    assert!(error.contains("choose another --save-context"), "{error}");
    assert_eq!(fs::read(&context).unwrap(), before);
    assert!(!file.exists());
    assert!(node.seen().iter().all(|seen| seen.op.id != "token.put"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_leaves_no_key_behind() {
    let node = Home::new(None).start();
    node.ok(INIT).await;
    let file = node.path("ci.pem");
    let args = ["access", "token", "create", "ci", "--owner", "ana"];
    let key = ["--role", "/=viewer", "--key-file", file.to_str().unwrap()];
    let args = [&args[..], &key].concat();
    node.ok(&[&args[..], &["--dry-run"]].concat()).await;
    assert_eq!(node.last("token.put").query("dryRun"), Some("true"));
    assert!(!file.exists());
    // One that is there already is what a real run would use.
    node.ok(&args).await;
    let real = node.last("token.put").json();
    node.ok(&[&args[..], &["--dry-run"]].concat()).await;
    let preview = node.last("token.put").json();
    assert_eq!(real["spec"]["publicKey"], preview["spec"]["publicKey"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_joins_with_an_invite() {
    let home = Home::new(Some("192.0.2.1:7000"));
    let node = home.start();
    node.ok(INIT).await;
    let invite = node.ok(&["fleet", "invite", "node"]).await;
    let invite = invite.trim();
    let join = async |more: &[&str], stdin: &str| {
        let args = [&["--output", "json", "fleet", "join", "-"], more].concat();
        node.roost_with(&args, stdin.as_bytes()).await
    };
    let output = join(&["--name", "barn"], invite).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let joined: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(joined["id"], home.fleet().id.to_string());
    let sent = json!({ "invite": invite, "name": "barn" });
    assert_eq!(node.last("fleet.join").json(), sent);
    assert!(join(&[], invite).await.status.success());
    let sent = json!({ "invite": invite, "name": null });
    assert_eq!(node.last("fleet.join").json(), sent);

    let before = node.seen().len();
    let damaged = join(&[], "roost-invite-damaged").await;
    assert_eq!(damaged.status.code(), Some(2));
    // Every user of the machine can read the arguments of a process.
    for command in [&["fleet", "join", invite][..], &["login", invite]] {
        let refused = node.fails(command, 2).await;
        assert!(
            refused.contains("`-`") && !refused.contains(invite),
            "{refused}"
        );
    }
    assert_eq!(node.seen().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_was_removed_says_so() {
    let home = Home::new(None);
    let node = Node::start(move |seen| match seen.op.id {
        "fleet.get" => ok(&Fleet {
            node: node_id(9),
            ..home.fleet()
        }),
        _ => home.answer(seen),
    });
    let fleet = node.ok(&["fleet", "status"]).await;
    let error = node.fails(INIT, 1).await;
    for said in [fleet, error] {
        assert!(said.contains("removed this node"), "{said}");
    }
    assert!(node.seen().iter().all(|seen| seen.op.id != "fleet.claim"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_context_is_chosen_by_its_name() {
    let home = Home::new(None);
    let node = home.start();
    node.ok(INIT).await;
    let error = node.fails(&["context", "use", "home"], 1).await;
    assert!(error.contains("no relay"), "{error}");
    let record = roost_fleet_core::RelayRecord {
        name: name("main"),
        url: "https://relay.example".into(),
        host_hints: Vec::new(),
        node: None,
        disabled: false,
    };
    home.push(RosterOp::SetRelay {
        relay: record,
        managed_by: None,
    });
    // These commands still go to the instance of their variable.
    let state = |shown: &Value| ["name", "current", "saved"].map(|field| shown[field].clone());
    let saved = [json!("home"), json!(false), json!(true)];
    assert_eq!(state(&node.json(&["context", "use", "home"]).await), saved);
    let contexts = node.json(&["context", "list"]).await;
    assert_eq!(state(&contexts["items"][0]), saved);
    node.fails(&["context", "use", "nobody"], 4).await;
    let instance = [json!("roost-test"), json!(true), json!(false)];
    assert_eq!(state(&node.json(&["context", "show"]).await), instance);
    let named = node.json(&["--context", "home", "context", "show"]).await;
    assert_eq!(state(&named), [json!("home"), json!(true), json!(true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn logging_out_deletes_the_key_that_roost_made() {
    let home = Home::new(None);
    let node = home.start();
    let done = node.json(INIT).await;
    let device = done["device"]["file"].as_str().unwrap();
    let output = node.roost(&["logout", "home"]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(!fs::exists(device).unwrap());
    assert!(
        stderr.contains("the authority key of the fleet is still here"),
        "{stderr}"
    );
    node.fails(&["logout", "home"], 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_where_it_is_found() {
    let home = Home::new(Some("192.0.2.1:7000"));
    let node = home.start();
    let address = node.json(&["fleet", "address"]).await;
    assert_eq!(address["fleet"], home.fleet().id.to_string());
    assert_eq!(address["node"]["node"], node_id(HOME).to_string());
    assert_eq!(address["node"]["direct"], json!(["192.0.2.1:7000"]));

    let text = node.ok(&["fleet", "address"]).await;
    let key = node.write("open.pem", "anybody can read this");
    let args = ["login", "--at", text.trim(), "--user", "ana"];
    node.fails(&args, 2).await;
    let args = [&args[..], &["--device-key", &key]].concat();
    let error = node.fails(&args, 1).await;
    assert!(error.contains("other users can read it"), "{error}");
    assert!(!node.path("config/roost/keys").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_without_an_invite_hears_what_to_run_elsewhere() {
    let node = Node::start(|_| problem(ProblemCode::Unauthenticated));
    let error = node.fails(&["login"], 2).await;
    assert!(
        error.contains("roost fleet invite device --user ana"),
        "{error}"
    );
    assert!(node.seen().is_empty());
}
