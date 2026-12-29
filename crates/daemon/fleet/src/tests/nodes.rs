//! Nodes, their settings and the relays, as objects of the API.

use std::{net::SocketAddr, time::Duration};

use roost_api::{
    CapacityOverride, NodeSettings, NodeSpec, NodeStatus, ProblemCode, PutRequest, RelayServerSpec,
    RelaySpec, RelayTls,
};
use roost_auth::{
    AclSpec, NodeRef, PolicyObject, PolicySpec, Principal, Privilege, RoleSpec, Subject,
};
use roost_fleet_core::RosterOp;
use roost_privd_proto::{CoreRequest, HostRequest};
use roost_service::WriteOptions;
use roost_transport::RelayConfig;
use roost_types::{Arch, Labels, MiB, Millis, Reach};
use serde_json::json;

use super::{
    rosters::{put_user, submit},
    world::{TestNode, World, eventually, name},
};

fn labels(role: &str) -> Labels {
    serde_json::from_value(serde_json::json!({ "role": role })).unwrap()
}

fn put(pool: &str, role: &str) -> PutRequest<NodeSpec> {
    PutRequest {
        labels: labels(role),
        spec: NodeSpec {
            pools: [name(pool)].into(),
            explicit_only: false,
        },
    }
}

async fn node_permit(
    at: &TestNode,
    op: &'static str,
    who: &Principal,
    called: &str,
) -> Result<roost_auth::Permit, roost_api::Problem> {
    let node = NodeRef::Name(name(called));
    let target = at.fleet.fleet.node_target(&node).await?;
    at.permit(op, who, &target)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_manager_of_the_fleet_moves_a_node() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let home = &world.nodes[0];
    for who in [
        world.nodes[1].root(),
        Principal::Node {
            node: world.nodes[1].id(),
        },
    ] {
        let refused = node_permit(home, "node.put", &who, "roost-2").await;
        assert_eq!(refused.unwrap_err().status, 403, "{who:?}");
    }
    let permit = node_permit(home, "node.put", &World::alice(), "roost-2").await;
    let permit = permit.unwrap();
    let fleet = &home.fleet.fleet;
    let plan = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    let planned = fleet.put_node(&permit, put("lab", "build"), plan).await;
    let planned = planned.unwrap();
    assert!(planned.changed);
    let id = world.nodes[1].id();
    assert!(home.roster().node(&id).unwrap().pools.is_empty());

    let done = fleet.put_node(&permit, put("lab", "build"), WriteOptions::default());
    let done = done.await.unwrap();
    assert_eq!(done.object.spec, planned.object.spec);
    assert_eq!(done.object.metadata.labels, labels("build"));
    world.agree().await;
    let elsewhere = world.nodes[1].roster();
    assert!(elsewhere.node(&id).unwrap().pools.contains(&name("lab")));

    let again = fleet.put_node(&permit, put("lab", "build"), WriteOptions::default());
    let again = again.await.unwrap();
    assert!(!again.changed);
    let version = done.object.metadata.resource_version;
    assert_eq!(again.object.metadata.resource_version, version);

    let stale = WriteOptions {
        if_match: Some("0".into()),
        ..WriteOptions::default()
    };
    let stale = fleet.put_node(&permit, put("other", "build"), stale).await;
    assert_eq!(stale.unwrap_err().status, 412);

    let away = &world.nodes[1];
    let permit = node_permit(away, "node.put", &World::alice(), "roost-2").await;
    let permit = permit.unwrap();
    let refused = (away.fleet.fleet).put_node(&permit, put("x", "y"), WriteOptions::default());
    assert_eq!(refused.await.unwrap_err().code, ProblemCode::Misdirected);
}

/// Eve may use every node of a pool, so whoever puts one there gives her a right on it.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_moves_a_node_to_a_pool_needs_what_others_get_on_it() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let home = &world.nodes[0];
    let mover = Principal::Service {
        name: name("mover"),
        node: home.id(),
    };
    let service = Subject::Service {
        name: name("mover"),
        node: name("roost-1"),
    };
    let role = |privilege| {
        PolicySpec::Role(RoleSpec {
            description: String::new(),
            privileges: [privilege].into(),
        })
    };
    let entry = |path: &str, subject, role| {
        PolicySpec::Acl(AclSpec {
            path: path.parse().unwrap(),
            subject,
            role: name(role),
            propagate: true,
        })
    };
    submit(home, put_user("eve")).await.unwrap();
    for (called, spec) in [
        ("mover", role(Privilege::FleetModify)),
        ("user", role(Privilege::NodeTarget)),
        ("mover", entry("/", service, "mover")),
        (
            "eve",
            entry("/pools/lab", Subject::User(name("eve")), "user"),
        ),
    ] {
        let object = PolicyObject::new(name(called), Labels::default(), None, &spec).unwrap();
        let write = RosterOp::PutPolicy(Box::new(object));
        submit(home, write).await.unwrap();
    }
    let fleet = &home.fleet.fleet;
    let write = async |pool| {
        let permit = node_permit(home, "node.put", &mover, "roost-2").await;
        let put = put(pool, "build");
        fleet
            .put_node(&permit.unwrap(), put, WriteOptions::default())
            .await
    };
    let refused = write("lab").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Forbidden);
    assert!(refused.detail.contains("node.target"), "{refused:?}");
    assert!(write("other").await.unwrap().changed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_what_it_knows_of_the_others() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let fleet = &world.nodes[0].fleet.fleet;
    let nodes = fleet.nodes(&World::alice(), false).await.unwrap();
    assert_eq!(nodes.len(), 2);
    let own = nodes
        .iter()
        .find(|node| node.status.id == world.nodes[0].id());
    let own = own.unwrap();
    assert!(own.status.home && own.status.online && own.status.host_config.is_some());
    let reach = [Reach::Internet, Reach::Lan, Reach::All];
    assert_eq!(own.status.guest_reach, reach.into());
    assert_eq!(fleet.nodes(&World::alice(), true).await.unwrap().len(), 1);
}

async fn look(near: &TestNode, at: &str) -> NodeStatus {
    let permit = node_permit(near, "node.get", &World::alice(), at).await;
    let node = near.fleet.fleet.node(&permit.unwrap()).await;
    node.unwrap().status
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offline_only_backend_does_not_offer_unrestricted_networking() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    world.nodes[1].fake.state().speaks = Some(|facts| {
        let mut blocked = facts["offers"][0].clone();
        blocked["blocked"] = json!(["unavailable"]);
        facts["offers"][0]["limits"]["maxNics"] = json!(0);
        facts["offers"].as_array_mut().unwrap().push(blocked);
    });
    let status = look(&world.nodes[0], "roost-2").await;
    assert!(status.online && status.problem.is_none(), "{status:?}");
    assert!(status.guest_reach.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_warns_when_a_peer_reports_a_different_host_architecture() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let [near, far] = [0, 1].map(|at| &world.nodes[at]);
    let joined = near.roster().node(&far.id()).unwrap().arch;

    far.fake.state().speaks = Some(|facts| facts["hostArch"] = json!("x86_64"));
    let x86 = look(near, "roost-2").await;
    far.fake.state().speaks = Some(|facts| facts["hostArch"] = json!("aarch64"));
    let arm = look(near, "roost-2").await;

    let (same, changed) = match joined {
        Arch::X86_64 => (x86, arm),
        Arch::Aarch64 => (arm, x86),
    };
    assert!(same.problem.is_none(), "{same:?}");
    assert_eq!(changed.arch, joined);
    let why = format!("joined as {joined}");
    assert!(
        changed.problem.as_deref().is_some_and(|p| p.contains(&why)),
        "{changed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_asked_what_it_can_do_when_somebody_looks_at_it() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let [near, far] = [0, 1].map(|at| &world.nodes[at]);
    far.fake.state().speaks = Some(|facts| {
        facts["cpu"] = json!({ "name": "Cortex-A72", "commonTypes": [], "aes": false });
        facts["virtualMachine"] = json!(true);
        facts["hostOs"] = json!("linux");
        facts["offers"][0]["accelerator"] = json!("kvm");
        facts["offers"][0]["vmmVersion"] = json!("11.1.2");
        let offers = facts["offers"].as_array_mut().unwrap();
        offers.push(json!({ "backend": "later", "power": 11 }));
    });
    let look = async || look(near, "roost-2").await;
    let status = look().await;
    assert!(status.online && status.problem.is_none(), "{status:?}");
    assert_eq!(status.cpu.as_ref().unwrap().name, "Cortex-A72");
    assert_eq!(status.virtual_machine, Some(true));
    assert_eq!(status.offers.len(), 1, "{:?}", status.offers);
    assert_eq!(status.host_os.as_deref(), Some("linux"));
    assert_eq!(status.offers[0].accelerator.as_deref(), Some("kvm"));
    assert_eq!(status.offers[0].vmm_version.as_deref(), Some("11.1.2"));

    far.fake.state().capacity.vcpus = 3;
    assert_eq!(look().await.capacity.vcpus, 3);
    world.nodes[1].power_off();
    let gone = look().await;
    assert!(!gone.online);
    assert_eq!((gone.capacity.vcpus, gone.cpu), (3, status.cpu));
    assert!(gone.problem.unwrap().starts_with("did not answer: "));

    world.nodes[1].power_on();
    far.fake.state().speaks = Some(|facts| *facts = json!({ "version": "9.0.0", "free": 1 }));
    let later = look().await;
    assert!(later.online && later.version == "9.0.0", "{later:?}");
    let why = "runs roost 9.0.0, and this release of roost cannot read what the node can do";
    assert_eq!(later.problem.as_deref(), Some(why));

    far.fake.state().speaks = Some(|facts| facts["offers"] = json!([{ "backend": "later" }]));
    let stranger = look().await;
    let why = "offers nothing that this release of roost can read";
    assert!(stranger.online && stranger.offers.is_empty());
    assert_eq!(stranger.problem.as_deref(), Some(why));

    far.fake.state().broken = Some(("advert", ProblemCode::Internal));
    let broken = look().await;
    let why = "does not say what it can do: no advert";
    assert!(broken.online);
    assert_eq!(broken.problem.as_deref(), Some(why));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_far_away_has_the_time_to_answer() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    world.quote_deadline = Millis(50);
    world.restart(0).await.unwrap();
    let [near, far] = [0, 1].map(|at| &world.nodes[at]);
    let late = Duration::from_millis(500);
    far.fake.state().slow.insert("advert", late);
    let status = look(near, "roost-2").await;
    assert!(status.online && status.problem.is_none(), "{status:?}");
    assert_eq!(status.offers.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_whose_clock_was_set_back_is_shown_as_it_is() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let [near, far] = [0, 1].map(|at| &world.nodes[at]);
    assert_eq!(look(near, "roost-2").await.capacity.vcpus, 64);
    far.fake.state().set_back = Millis(60 * 60 * 1000);
    far.fake.state().capacity.vcpus = 32;
    assert_eq!(look(near, "roost-2").await.capacity.vcpus, 32);
}

fn with_labels<S>(spec: S) -> PutRequest<S> {
    PutRequest {
        labels: Labels::default(),
        spec,
    }
}

fn relay_server() -> Option<RelayServerSpec> {
    relay_at("127.0.0.1:9".parse().unwrap())
}

fn relay_at(bind: SocketAddr) -> Option<RelayServerSpec> {
    Some(RelayServerSpec {
        bind,
        url: "http://127.0.0.1:9".into(),
        tls: RelayTls::None,
        limits: Default::default(),
    })
}

/// What the node asked of its relay: to run or not to run.
fn relay_requests(node: &TestNode) -> Vec<bool> {
    let requests = node.host.requests();
    let relay = requests.iter().filter_map(|request| match request {
        HostRequest::Core(CoreRequest::Relay { run }) => Some(*run),
        _ => None,
    });
    relay.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_starts_again_when_its_node_joins_another_fleet() {
    let world = World::new(&["roost-1", "roost-2"]).await;
    world.claim(0).await.unwrap();
    let node = &world.nodes[1];
    let settings = NodeSettings {
        relay: relay_server(),
        ..NodeSettings::default()
    };
    let permit = node.as_root("node.settings.put", &node.node_target(node.id()));
    let put =
        (node.fleet.fleet).put_settings(&permit, with_labels(settings), WriteOptions::default());
    put.await.unwrap();
    eventually("the relay runs", async || {
        relay_requests(node).ends_with(&[true])
    })
    .await;

    world.join(1).await.unwrap();
    eventually("the relay starts again", async || {
        relay_requests(node).ends_with(&[true, false, true])
    })
    .await;
    let config = node.deps.host.paths().relay().join("config.toml");
    assert_eq!(
        RelayConfig::read(&config).unwrap().fleet,
        world.nodes[0].roster().fleet_id()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_that_its_relay_does_not_work() {
    let world = World::new(&["roost-1"]).await;
    let node = &world.nodes[0];
    let fleet = &node.fleet.fleet;
    let set = async |relay| {
        let settings = with_labels(NodeSettings {
            relay,
            ..NodeSettings::default()
        });
        let permit = node.as_root("node.settings.put", &node.node_target(node.id()));
        let put = fleet.put_settings(&permit, settings, WriteOptions::default());
        put.await.unwrap();
    };
    let problem = async || {
        let permit = node.as_root("node.get", &node.node_target(node.id()));
        fleet.node(&permit).await.unwrap().status.relay_problem
    };
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    set(relay_at(address)).await;
    eventually("the node says it", async || {
        problem()
            .await
            .is_some_and(|why| why.contains(&address.to_string()))
    })
    .await;

    let _relay = std::net::TcpListener::bind(address).unwrap();
    set(relay_at(address)).await;
    set(None).await;
    set(relay_at(address)).await;
    eventually("all is well", async || problem().await.is_none()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_keeps_its_settings_itself() {
    let mut world = World::fleet(&["roost-1", "roost-2"]).await;
    let node = &world.nodes[1];
    let settings = NodeSettings {
        capacity: CapacityOverride {
            memory: Some(MiB(1024)),
            ..CapacityOverride::default()
        },
        relay: relay_server(),
        ..NodeSettings::default()
    };
    let new = WriteOptions {
        if_match: Some("0".into()),
        ..WriteOptions::default()
    };
    let permit = node_permit(node, "node.settings.put", &World::alice(), "roost-2").await;
    let permit = permit.unwrap();
    let fleet = &node.fleet.fleet;
    let done = fleet.put_settings(&permit, with_labels(settings.clone()), new.clone());
    let done = done.await.unwrap();
    assert!(done.changed);
    let again = WriteOptions::default();
    let again = fleet.put_settings(&permit, with_labels(settings.clone()), again);
    assert!(!again.await.unwrap().changed);
    let stale = fleet.put_settings(&permit, with_labels(NodeSettings::default()), new);
    assert_eq!(stale.await.unwrap_err().status, 412);

    // The settings ask for a relay, which has to know the fleet before it starts.
    let directory = node.deps.host.paths().relay();
    eventually("the relay is told to run", async || {
        relay_requests(node).ends_with(&[true])
    })
    .await;
    assert!(directory.join("config.toml").exists());

    let elsewhere = &world.nodes[0];
    let permit = node_permit(elsewhere, "node.settings.get", &World::alice(), "roost-2").await;
    let elsewhere = elsewhere.fleet.fleet.settings(&permit.unwrap()).await;
    assert_eq!(elsewhere.unwrap_err().code, ProblemCode::Misdirected);

    world.restart(1).await.unwrap();
    let node = &world.nodes[1];
    let permit = node_permit(node, "node.settings.get", &World::alice(), "roost-2").await;
    let stored = node.fleet.fleet.settings(&permit.unwrap()).await.unwrap();
    assert_eq!(stored.spec, settings);
    assert_eq!(stored.metadata, done.object.metadata);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_belongs_to_the_fleet_and_to_its_manager() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let home = &world.nodes[0];
    let target = home.fleet.fleet.relay_target(&name("main")).await.unwrap();
    let permit = |op| home.permit(op, &World::alice(), &target).unwrap();
    let relay = |url: &str, node: &str| {
        with_labels(RelaySpec {
            url: url.into(),
            host_hints: Vec::new(),
            node: Some(name(node)),
            disabled: false,
        })
    };
    let by = |manager: Option<&str>| WriteOptions {
        manager: manager.map(|manager| name(manager).into()),
        ..WriteOptions::default()
    };
    let (put, fleet) = (permit("relay.put"), &home.fleet.fleet);
    let url = "https://relay.example.net";
    let unknown = fleet.put_relay(&put, relay(url, "roost-9"), by(None)).await;
    assert_eq!(unknown.unwrap_err().code, ProblemCode::NotFound);
    let done = fleet
        .put_relay(&put, relay(url, "roost-2"), by(Some("nix")))
        .await;
    let done = done.unwrap().object;
    assert_eq!(done.metadata.managed_by, Some(name("nix").into()));
    assert_eq!(done.spec, relay(url, "roost-2").spec);
    world.agree().await;
    let elsewhere = world.nodes[1]
        .fleet
        .fleet
        .relays(&World::alice())
        .await
        .unwrap();
    assert_eq!(elsewhere[0].metadata.managed_by, Some(name("nix").into()));

    let other = relay("https://other.example.net", "roost-2");
    let refused = fleet.put_relay(&put, other.clone(), by(Some("tofu"))).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::ManagedByOther);
    let moved = fleet.put_relay(&put, other.clone(), by(Some("nix"))).await;
    assert_eq!(moved.unwrap().object.spec, other.spec);

    let delete = permit("relay.delete");
    let refused = fleet.delete_relay(&delete, by(Some("tofu"))).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::ManagedByOther);
    fleet.delete_relay(&delete, by(Some("nix"))).await.unwrap();
    let gone = fleet.delete_relay(&delete, by(Some("nix"))).await;
    assert_eq!(gone.unwrap_err().code, ProblemCode::NotFound);
    world.agree().await;
    assert_eq!(world.nodes[1].roster().relays().count(), 0);
}

/// Whoever applies a manifest may ask any node what is his, and the home node may be another one
/// the next time.
#[tokio::test(flavor = "multi_thread")]
async fn every_node_knows_who_manages_another_one() {
    let world = World::fleet(&["roost-1", "roost-2"]).await;
    let [home, away] = [0, 1].map(|at| &world.nodes[at]);
    let by_nix = || WriteOptions {
        manager: Some(name("nix").into()),
        adopt: true,
        ..WriteOptions::default()
    };
    let permit = node_permit(home, "node.put", &World::alice(), "roost-2").await;
    let permit = permit.unwrap();
    let write = async || {
        let written = home
            .fleet
            .fleet
            .put_node(&permit, put("lab", "db"), by_nix());
        written.await.unwrap().changed
    };
    assert!(write().await);
    assert!(!write().await);
    let manager = async || {
        world.agree().await;
        let look = node_permit(away, "node.get", &World::alice(), "roost-2").await;
        let node = away.fleet.fleet.node(&look.unwrap()).await.unwrap();
        node.metadata.managed_by
    };
    assert_eq!(manager().await, Some(name("nix").into()));

    let release = WriteOptions {
        release: true,
        ..by_nix()
    };
    let target = NodeRef::Name(name("roost-2"));
    let target = home.fleet.fleet.node_target(&target).await.unwrap();
    let permit = home.as_root("node.delete", &target);
    (home.fleet.fleet.remove_node(&permit, release))
        .await
        .unwrap();
    assert_eq!(manager().await, None);
}

/// What a node, its settings and a relay have in common: `force` counts against the manager that
/// the permit names, and against nobody who came later.
#[tokio::test(flavor = "multi_thread")]
async fn force_takes_an_object_from_the_manager_that_the_permit_names() {
    let world = World::fleet(&["roost-1"]).await;
    let home = &world.nodes[0];
    let fleet = &home.fleet.fleet;
    let node = NodeRef::Name(name("roost-1"));
    let node = fleet.node_target(&node).await.unwrap();
    let relay = fleet.relay_target(&name("main")).await.unwrap();
    let permit = |op, target: &roost_auth::Target, manager: &str| {
        let target = roost_auth::Target {
            managed_by: Some(name(manager).into()),
            ..target.clone()
        };
        home.permit(op, &World::alice(), &target).unwrap()
    };
    let by = |manager: &str, force| WriteOptions {
        manager: Some(name(manager).into()),
        adopt: true,
        force,
        ..WriteOptions::default()
    };
    let relay_spec = with_labels(RelaySpec {
        url: "https://relay.example.net".into(),
        host_hints: Vec::new(),
        node: None,
        disabled: false,
    });
    let write = async |op, permit: roost_auth::Permit, options| match op {
        "node.put" => {
            let done = fleet.put_node(&permit, put("lab", "db"), options).await?;
            Ok(done.object.metadata.managed_by)
        }
        "node.settings.put" => {
            let settings = with_labels(NodeSettings::default());
            let done = fleet.put_settings(&permit, settings, options).await?;
            Ok(done.object.metadata.managed_by)
        }
        _ => {
            let done = fleet
                .put_relay(&permit, relay_spec.clone(), options)
                .await?;
            Ok(done.object.metadata.managed_by)
        }
    };
    for (op, target) in [
        ("node.put", &node),
        ("node.settings.put", &node),
        ("relay.put", &relay),
    ] {
        let first = write(op, permit(op, target, "tofu"), by("tofu", false)).await;
        assert_eq!(first.unwrap(), Some(name("tofu").into()), "{op}");
        for (named, force) in [("tofu", false), ("nix", true)] {
            let refused: Result<_, roost_api::Problem> =
                write(op, permit(op, target, named), by("hand", force)).await;
            assert_eq!(
                refused.unwrap_err().code,
                ProblemCode::ManagedByOther,
                "{op}"
            );
        }
        let taken = write(op, permit(op, target, "tofu"), by("hand", true)).await;
        assert_eq!(taken.unwrap(), Some(name("hand").into()), "{op}");
    }
    assert_eq!(
        fleet.settings_manager().await.unwrap(),
        Some(name("hand").into())
    );

    let drop = async |named, force| {
        let permit = permit("relay.delete", &relay, named);
        fleet.delete_relay(&permit, by("tofu", force)).await
    };
    assert!(drop("tofu", true).await.is_err());
    drop("hand", true).await.unwrap();
}

/// roostd can end while it copies a system, and nobody else would remove so large a file.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_system_that_root_never_saw_is_gone_after_a_restart() {
    let mut world = World::new(&["roost-1"]).await;
    let directory = world.nodes[0].deps.host.paths().daemon().join("system");
    std::fs::create_dir_all(&directory).unwrap();
    let write = |file: &str| std::fs::write(directory.join(file), "x").unwrap();
    let left = || std::fs::read_dir(&directory).unwrap().count();
    write("release");
    write("image");
    world.restart(0).await.unwrap();
    assert_eq!(left(), 0);

    // Root is at work on this one.
    for file in ["release", "image", "request"] {
        write(file);
    }
    world.restart(0).await.unwrap();
    assert_eq!(left(), 3);
}
