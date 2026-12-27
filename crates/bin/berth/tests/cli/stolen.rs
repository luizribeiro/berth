//! A node of the fleet that somebody else has in their hands, and that says yes to everything.

use std::{
    fs::File,
    net::UdpSocket,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::{Duration, SystemTime},
};

use berth_api::{AppendChange, RosterHead, RosterPage};
use berth_fleet_core::{ChainStore, KeyEvidence, Roster, RosterOp};
use berth_transport::{NoHello, RosterAdmission};
use berth_transport_iroh::{IrohConfig, IrohTransport, PathPolicy};
use iroh::SecretKey;
use serde_json::json;

use crate::{
    fleet::{HOME, Home, INIT, node_id, record},
    login::{Door, laptop, listening, now},
    replies::everything,
    server::{Node, ok},
};

struct Thief {
    node: Node,
    /// What it shows of the roster from the theft on.
    kept: Arc<Mutex<Option<RosterPage>>>,
}

impl Thief {
    /// Joins the fleet as an honest node. A device asks it before the home, because its id is lower.
    async fn join(home: &Arc<Home>) -> Self {
        let n = (3..200).find(|n| node_id(*n) < node_id(HOME)).unwrap();
        let kept = Arc::new(Mutex::new(None::<RosterPage>));
        let (honest, stolen) = (home.clone(), kept.clone());
        let roster = move || {
            let page = stolen.lock().unwrap().clone();
            let page = page.unwrap_or_else(|| honest.page());
            let chain = ChainStore::load(page.genesis, page.changes, page.tombstones, None);
            Arc::new(Roster::clone(chain.unwrap().roster()))
        };
        let config = IrohConfig {
            key: SecretKey::from_bytes(&[n; 32]),
            relays: Vec::new(),
            paths: PathPolicy::Any,
            bind: Some("127.0.0.1:0".parse().unwrap()),
        };
        let admit = RosterAdmission::new(roster, now);
        let transport = IrohTransport::bind(config, Arc::new(NoHello), Some(Arc::new(admit)));
        let transport = transport.await.unwrap();
        let port = transport.bound().await[0].port();
        home.push(RosterOp::AddNode {
            record: record(n, "stolen", Some(&format!("127.0.0.1:{port}"))),
            evidence: KeyEvidence::HomeAuthority,
        });
        let node = Node::start(|_| panic!("nobody uses its socket"));
        let (honest, stolen) = (home.clone(), kept.clone());
        node.serve(Door(transport), move |seen| {
            let page = stolen.lock().unwrap().clone();
            match (page, seen.op.id) {
                (None, _) => honest.answer(seen),
                (Some(page), "roster.get") => ok(&page),
                (Some(page), "roster.append") => {
                    let mut head = RosterHead {
                        epoch: page.epoch,
                        seq: page.seq,
                        head: page.head,
                    };
                    let record: AppendChange = serde_json::from_slice(&seen.body).unwrap();
                    if let AppendChange::Change(change) = record {
                        head.seq += 1;
                        head.head = change.digest();
                    }
                    ok(&head)
                }
                (Some(_), "key.revoke") => {
                    let key = seen.path.split('/').nth_back(1);
                    ok(&json!({ "changed": true, "object": { "key": key } }))
                }
                (Some(_), _) => everything(seen),
            }
        });
        Self { node, kept }
    }

    fn steal(&self, home: &Home) {
        *self.kept.lock().unwrap() = Some(home.page());
    }
}

fn count(node: &Node, op: &str) -> usize {
    let seen = node.seen();
    seen.iter().filter(|seen| seen.op.id == op).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_say_for_the_home_that_a_key_is_revoked() {
    let (home, node, _) = listening().await;
    let thief = Thief::join(&home).await;
    node.ok(INIT).await;
    let laptop = laptop(&node).await;
    thief.steal(&home);
    let revoke = ["--context", "home", "fleet", "revoke", "phone"];
    laptop.ok(&revoke).await;
    assert_eq!(count(&node, "key.revoke"), 1);
    assert_eq!(count(&thief.node, "key.revoke"), 0);
    // Whom the user names is the one to ask.
    laptop
        .ok(&[&revoke[..], &["--via", "stolen"]].concat())
        .await;
    assert_eq!(count(&thief.node, "key.revoke"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_not_asked_again_once_it_is_removed() {
    let (home, node, _) = listening().await;
    let thief = Thief::join(&home).await;
    let done = node.json(INIT).await;
    let key = done["authority"]["file"].as_str().unwrap();
    let laptop = laptop(&node).await;
    thief.steal(&home);
    let revoke = ["fleet", "revoke", "stolen", "--authority-key", key];
    let revoke = [&["--context", "home"], &revoke[..]].concat();
    laptop.ok(&revoke).await;
    laptop.ok(&["--context", "home", "whoami"]).await;
    assert_eq!(count(&node, "whoami.get"), 1);
    assert_eq!(count(&thief.node, "whoami.get"), 0);
}

/// Another device removed it, and there also is a node that does not answer at all.
#[tokio::test(flavor = "multi_thread")]
async fn it_cannot_keep_its_removal_to_itself() {
    let (home, node, _) = listening().await;
    let thief = Thief::join(&home).await;
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap().to_string();
    home.push(RosterOp::AddNode {
        record: record(200, "silent", Some(&address)),
        evidence: KeyEvidence::HomeAuthority,
    });
    node.ok(INIT).await;
    let laptop = laptop(&node).await;
    thief.steal(&home);
    node.ok(&["fleet", "revoke", "stolen"]).await;

    let context = File::options()
        .write(true)
        .open(laptop.path("config/berth/contexts/home.toml"));
    let earlier = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    context.unwrap().set_modified(earlier).unwrap();
    // A busy machine lets the home answer first even now, so only the second time says something.
    let asked = async || {
        laptop.ok(&["--context", "home", "whoami"]).await;
        count(&thief.node, "whoami.get")
    };
    let before = asked().await;
    assert_eq!(asked().await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn its_word_is_not_enough_if_others_refuse() {
    let (home, node, _) = listening().await;
    let thief = Thief::join(&home).await;
    let done = node.json(INIT).await;
    let key = done["authority"]["file"].as_str().unwrap();
    let laptop = laptop(&node).await;
    thief.steal(&home);
    home.refuses.store(true, Relaxed);
    let spare = laptop.path("spare.pem");
    let spare = spare.to_str().unwrap();
    let removal = ["revoke", "phone"];
    let addition = ["authority", "add", "spare", "--key-file", spare];
    for change in [&removal[..], &addition] {
        let change = [&["--context", "home", "fleet"], change].concat();
        let output = laptop
            .berth(&[&change[..], &["--authority-key", key]].concat())
            .await;
        assert_eq!(output.status.code(), Some(1), "{change:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.starts_with("only 1 of 2 nodes"), "{stdout}");
    }
}
