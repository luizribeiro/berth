//! A device that is not the node, over the real transport.

use std::{
    fs,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use iroh::SecretKey;
use roost_auth::{Signed, Signer as _};
use roost_fleet_core::{
    Assurance, InviteToken, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, Roster, RosterOp,
};
use roost_transport::{Incoming, Listener, NoHello, RosterAdmission};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy};
use roost_types::{Generation, UnixMillis};
use tokio::sync::watch;

use crate::{
    fleet::{HOME, Home, INIT, device_id, key, name},
    replies::everything,
    server::Node,
};

pub fn now() -> UnixMillis {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    UnixMillis(u64::try_from(since.as_millis()).unwrap())
}

pub struct Door(pub IrohTransport);

#[async_trait]
impl Listener for Door {
    async fn accept(&self) -> Option<Incoming> {
        self.0.listener().accept().await
    }
}

/// A claimed fleet whose home node listens on a port, and that port.
pub async fn listening() -> (Arc<Home>, Node, u16) {
    // The roster names the port, which is known only when the transport runs.
    let (roster, asked) = watch::channel(None::<Arc<Home>>);
    let current = move || {
        let home = asked.borrow().clone().unwrap();
        let roster: Roster = home.chain.lock().unwrap().roster().clone();
        Arc::new(roster)
    };
    let config = IrohConfig {
        key: SecretKey::from_bytes(&[HOME; 32]),
        relays: Vec::new(),
        paths: PathPolicy::Any,
        bind: Some("127.0.0.1:0".parse().unwrap()),
    };
    let admit = RosterAdmission::new(current, now);
    let transport = IrohTransport::bind(config, Arc::new(NoHello), Some(Arc::new(admit)));
    let transport = transport.await.unwrap();
    let port = transport.bound().await[0].port();
    let home = Home::new(Some(&format!("127.0.0.1:{port}")));
    roster.send(Some(home.clone())).unwrap();
    let node = home.start();
    let answers = home.clone();
    node.serve(Door(transport), move |seen| answers.answer(seen));
    (home, node, port)
}

/// A device without a socket of any node.
pub fn away() -> Node {
    Node::start(|_| panic!("a context goes before the socket of this machine"))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_lets_a_device_in_until_it_logs_out() {
    let (home, node, _) = listening().await;
    node.ok(INIT).await;
    let invite = ["fleet", "invite", "device", "--user", "ana"];
    let token = node.ok(&invite).await;
    let tablet = away();
    let login = ["login", "-", "--device", "tablet"];
    let output = tablet.roost_with(&login, token.as_bytes()).await;
    let (stdout, stderr) = (output.stdout, output.stderr);
    let (stdout, stderr) = [stdout, stderr]
        .map(|text| String::from_utf8(text).unwrap())
        .into();
    assert!(output.status.success(), "{stderr}");
    for trusted in ["software root key", "attic", &home.fleet().id.to_string()] {
        assert!(stdout.contains(trusted), "{trusted} is not in {stdout}");
    }
    let status = ["--context", "home", "fleet", "status"];
    assert!(tablet.ok(&status).await.contains("software root key"));
    tablet.fails(&login, 2).await;

    tablet.ok(&["logout", "home", "--revoke"]).await;
    assert_eq!(node.last("key.revoke").op.id, "key.revoke");
    let keys = tablet.path("config/roost/keys");
    assert_eq!(fs::read_dir(keys).unwrap().count(), 0);
}

/// shows login on any
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_the_fleet_has_needs_no_invite() {
    let (_home, node, port) = listening().await;
    let done = node.json(INIT).await;
    let key = done["device"]["file"].as_str().unwrap();
    let address = node.ok(&["fleet", "address"]).await;
    let laptop = away();
    let direct = format!("127.0.0.1:{port}");
    let login = |user| {
        let args = ["login", "--at", address.trim(), "--user", user];
        [&args[..], &["--device-key", key, "--direct", &direct]].concat()
    };
    // A key works only for the user that the fleet has it for.
    let error = laptop.fails(&login("eva"), 1).await;
    assert!(error.contains("does not have this device"), "{error}");
    let keys = laptop.path("config/roost/keys");
    assert_eq!(fs::read_dir(&keys).unwrap().count(), 0);

    let before = node.seen().len();
    laptop.ok(&login("ana")).await;
    let asked: Vec<_> = node.seen()[before..]
        .iter()
        .map(|seen| seen.op.id)
        .collect();
    assert!(asked.contains(&"roster.get"), "{asked:?}");
    assert!(!asked.contains(&"invite.accept"), "{asked:?}");
    laptop.ok(&["--context", "home", "whoami"]).await;
    assert!(fs::exists(key).unwrap());
    assert_eq!(fs::read_dir(&keys).unwrap().count(), 1);
}

/// A device with the context `home`, which also has a daemon of its own.
pub async fn laptop(node: &Node) -> Node {
    let invite = ["fleet", "invite", "device", "--user", "ana"];
    let token = node.ok(&invite).await;
    let laptop = Node::start(everything);
    let login = ["login", "-", "--device", "tablet"];
    let output = laptop.roost_with(&login, token.as_bytes()).await;
    assert!(output.status.success());
    let note = String::from_utf8(output.stderr).unwrap();
    assert!(note.contains("ROOST_INSTANCE is set"), "{note}");
    laptop
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_does_not_remove_itself_with_the_one_that_let_it_in() {
    let (home, node, _) = listening().await;
    node.ok(INIT).await;
    // The phone is stolen now. It has let in this tablet, and one of the thief since.
    let token = node
        .ok(&["fleet", "invite", "device", "--user", "ana"])
        .await;
    let mut token: InviteToken = token.trim().parse().unwrap();
    let grant = token.grant.peek_unverified().unwrap();
    token.grant = Signed::sign(&grant, &key(51)).unwrap();
    let tablet = Node::start(everything);
    let login = ["login", "-", "--device", "tablet"];
    let output = tablet.roost_with(&login, token.to_text().as_bytes()).await;
    assert!(output.status.success(), "{output:?}");
    let grant = KeyGrant {
        name: name("evil"),
        key: key(60).public(),
        owner: KeyOwner::Device {
            user: home.unique(&name("ana")),
        },
        assurance: Assurance::Software,
        roles_ceiling: None,
        not_after: None,
    };
    let binding = KeyBinding {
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

    let revoke = [
        "--context",
        "home",
        "fleet",
        "revoke",
        "phone",
        "--with-approved",
    ];
    let done = tablet.json(&revoke).await;
    assert_eq!(done["alsoRevoked"].as_array().unwrap().len(), 1);
    assert_eq!(done["alsoRevoked"][0]["name"], "evil");
    assert_eq!(done["stillWork"][0]["name"], "tablet");
    let seen = node.seen();
    let revoked: Vec<_> = (seen.iter().filter(|seen| seen.op.id == "key.revoke"))
        .map(|seen| seen.path.split('/').nth_back(1).unwrap().to_owned())
        .collect();
    assert_eq!(revoked, [51, 60].map(|n| device_id(n).to_string()));
}

/// Otherwise a command that deletes something does so in another place than the one that was typed.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_typed_goes_before_the_variables() {
    let (_home, node, _) = listening().await;
    node.ok(INIT).await;
    let laptop = laptop(&node).await;
    let asked = async |args: &[&str], context: Option<&str>| {
        let mut command = laptop.command(args);
        command.envs(context.map(|context| ("ROOST_CONTEXT", context)));
        let count = |node: &Node| {
            let seen = node.seen();
            seen.iter()
                .filter(|seen| seen.op.id == "whoami.get")
                .count()
        };
        let before = (count(&node), count(&laptop));
        let output = command.output().await.unwrap();
        let after = (count(&node), count(&laptop));
        (
            output.status.code().unwrap(),
            after.0 - before.0,
            after.1 - before.1,
        )
    };
    let both = ["--context", "home", "--instance", "roost-test", "whoami"];
    let (context, instance) = ([both[0], both[1], both[4]], [both[2], both[3], both[4]]);
    assert_eq!(asked(&instance, Some("home")).await, (0, 0, 1));
    let after = [instance[2], instance[0], instance[1]];
    assert_eq!(asked(&after, Some("home")).await, (0, 0, 1));
    assert_eq!(asked(&context, None).await, (0, 1, 0));
    assert_eq!(asked(&["whoami"], Some("home")).await, (0, 1, 0));
    assert_eq!(asked(&["whoami"], None).await, (0, 0, 1));
    assert_eq!(asked(&both, None).await, (2, 0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_context_that_a_variable_hides_is_no_surprise() {
    let (_home, node, _) = listening().await;
    node.ok(INIT).await;
    let laptop = laptop(&node).await;
    let said = async |args: &[&str], variables: &[(&str, &str)]| {
        let mut command = laptop.command(args);
        command.env_remove("ROOST_INSTANCE");
        let output = command
            .envs(variables.iter().copied())
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let instance = [("ROOST_INSTANCE", "roost-test")];
    for args in [&["context", "use", "home"][..], &["context", "list"]] {
        let note = said(args, &instance).await;
        assert!(note.contains("ROOST_INSTANCE is set"), "{note}");
        assert_eq!(said(args, &[]).await, "");
        let both = [instance[0], ("ROOST_CONTEXT", "home")];
        assert_eq!(said(args, &both).await, "");
    }
}
