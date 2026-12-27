//! Who gets the guest agent, and what a VM without it says.
#![allow(clippy::unwrap_used)]

mod common;

use berth_api::{AgentState, ProblemCode, Vm};
use berth_auth::{PolicySpec, ProjectSpec};
use berth_caps::Cap;
use berth_privd_proto::{HostRequest, StorageRequest, VolumeOp};
use berth_service::{PowerVerb, WriteOptions};
use berth_spec::VmPhase;
use berth_types::{AgentInstall, LoginName, Millis, VmId};
use serde_json::{Value, json};

use berth_vmm_proto::{AgentEvent, VmmEvent};
use common::{Node, Proxy, World, berthd, create, id, name};

/// What the seeds of the VM say, in the order in which they were written.
fn seeds(world: &World, of: VmId) -> Vec<Value> {
    let requests = world.host.fake.requests().into_iter();
    let seeds = requests.filter_map(|request| match request {
        HostRequest::Storage(StorageRequest::Volume(VolumeOp::WriteSeed { vm, iso, .. })) => {
            (vm == of).then_some(iso)
        }
        _ => None,
    });
    seeds
        .map(|iso| serde_json::from_slice(&iso).unwrap())
        .collect()
}

/// The first disk of a VM that starts from an image.
fn system(world: &World) -> Value {
    let image = format!("sha256:{}", world.storage.add_image("system", 1));
    json!({ "root": { "source": { "image": image }, "size": 1 } })
}

async fn with_system(world: &World, node: &Node, called: &str, spec: Value) -> Vm {
    let mut whole = json!({ "disks": system(world) });
    berth_spec::merge(&mut whole, spec);
    node.create(called, whole).await
}

/// A VM that boots from a volume that is there already.
async fn with_volume(node: &Node, called: &str, spec: Value) -> Vm {
    let mut whole = json!({ "disks": { "root": { "source": { "volume": called } } } });
    berth_spec::merge(&mut whole, spec);
    node.add_volume(called, 1).await;
    node.create(called, whole).await
}

fn why(vm: &Vm) -> (AgentState, &str) {
    let agent = &vm.status.agent;
    (agent.state, agent.reason.as_deref().unwrap_or_default())
}

const TOO_LONG: Millis = Millis(6 * 60_000);

#[tokio::test]
async fn a_new_guest_finds_the_agent_without_a_word_about_it() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let vm = with_system(&world, &node, "web", json!({})).await;
    let installs = (
        AgentState::Starting,
        "the guest installs it while it boots first",
    );
    assert_eq!(why(&vm), installs);
    let seed = &seeds(&world, id(&vm))[0];
    assert_eq!(seed["agent"], "/agent");
    assert_eq!(seed["metadata"]["name"], "web");

    world.clock.pass(TOO_LONG);
    let now = node.vm(id(&vm)).await;
    assert_eq!(why(&now).0, AgentState::Absent);
    assert!(why(&now).1.contains("may have no cloud-init"), "{now:?}");
    assert!(now.status.conditions.is_empty(), "it is no fault");
    world.clock.go_back(TOO_LONG);

    // It had no time to install anything, so the next run is as good as the first.
    let vm = id(&vm);
    assert_eq!(
        why(&node.power(vm, PowerVerb::Stop).await),
        (AgentState::Absent, "")
    );
    assert_eq!(why(&node.power(vm, PowerVerb::Start).await), installs);

    // Nobody waits again for what did not come in time.
    let _proxy = Proxy::serve(&world, vm).await;
    world.host.ends_later(TOO_LONG);
    node.power(vm, PowerVerb::Stop).await;
    let started = node.power(vm, PowerVerb::Start).await;
    assert_eq!(why(&started).0, AgentState::Absent);
    assert!(why(&started).1.contains("may have no cloud-init"));
}

#[tokio::test]
async fn new_keys_wait_for_an_agent_that_is_still_to_come_and_not_for_a_restart() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let vm = with_system(
        &world,
        &node,
        "web",
        json!({ "cloudInit": { "user": "eva" } }),
    )
    .await;
    let keys = json!({ "cloudInit": { "sshAuthorizedKeys": ["ssh-ed25519 AAAA eva"] } });
    let changed = node.patch(id(&vm), keys, WriteOptions::default()).await;
    let now = changed.unwrap().object;
    assert_eq!(now.status.agent.state, AgentState::Starting);
    assert_eq!(now.status.pending_restart, Vec::<String>::new());
    world.clock.pass(TOO_LONG);
    let now = node.vm(id(&vm)).await;
    assert_eq!(now.status.agent.state, AgentState::Absent);
    let pending = now.status.pending_restart;
    assert_eq!(pending, ["cloudInit.sshAuthorizedKeys"]);
}

/// A running VM that nobody gave the agent, and whose image has one all the same.
async fn with_own_agent(world: &World, node: &Node) -> (VmId, Proxy) {
    let off = json!({ "agent": { "install": "off" } });
    let vm = id(&with_system(world, node, "web", off).await);
    let mut proxy = Proxy::serve(world, vm).await;
    let connected = AgentEvent::connected("1.0");
    proxy.tell(VmmEvent::Agent(connected)).await;
    let report = AgentEvent::report(common::report("debian"));
    proxy.tell(VmmEvent::Agent(report)).await;
    let hears = async || (node.vm(vm).await.status.agent.user == debian()).then_some(());
    node.eventually("the node heard it", hears).await;
    (vm, proxy)
}

fn debian() -> Option<LoginName> {
    Some("debian".parse().unwrap())
}

#[tokio::test]
async fn an_agent_that_answered_once_is_expected_again() {
    let world = World::new();
    let node = world.boot().await;
    let (vm, proxy) = with_own_agent(&world, &node).await;
    drop(proxy);
    node.power(vm, PowerVerb::Stop).await;
    let copy = node.a_clone("copy");
    let permit = node.on_credentials("vm.clone", vm).await;
    let copy = node.copy(&permit, vm, copy).await.unwrap();
    assert_eq!(node.finished(&copy.operation).await.error, None);
    for vm in [vm, id(&copy.vm)] {
        let started = node.power(vm, PowerVerb::Start).await;
        assert_eq!(why(&started), (AgentState::Starting, ""));
        assert_eq!(started.status.agent.user, debian());
        world.clock.pass(TOO_LONG);
        let now = node.vm(vm).await;
        assert!(
            why(&now).1.contains("answered in an earlier run"),
            "{now:?}"
        );
        world.clock.go_back(TOO_LONG);
    }

    // Somebody has removed it in the guest.
    let _proxy = Proxy::serve(&world, vm).await;
    world.host.ends_later(TOO_LONG);
    node.power(vm, PowerVerb::Stop).await;
    let started = node.power(vm, PowerVerb::Start).await;
    assert_eq!(why(&started), (AgentState::Absent, "agent.install is off"));
}

#[test]
fn a_host_that_goes_down_does_not_take_along_what_an_agent_said() {
    let world = World::new();
    let vm = berthd(async {
        let node = world.boot().await;
        let (vm, _proxy) = with_own_agent(&world, &node).await;
        world.host.looked().await;
        vm
    });
    world.host.reboot(&[vm]);
    berthd(async {
        let node = world.boot().await;
        let vm = node.settled(vm, VmPhase::Running).await;
        assert_eq!(why(&vm), (AgentState::Starting, ""));
        assert_eq!(vm.status.agent.user, debian());
    });
}

#[tokio::test]
async fn a_vm_without_the_agent_says_why() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let off = json!({ "agent": { "install": "off" } });
    let vm = with_system(&world, &node, "quiet", off.clone()).await;
    assert_eq!(why(&vm), (AgentState::Absent, "agent.install is off"));
    assert!(seeds(&world, id(&vm)).is_empty());

    // The disk with what somebody said about the guest is there all the same.
    let mut named = off;
    named["cloudInit"] = json!({ "hostname": "other" });
    let vm = with_system(&world, &node, "named", named).await;
    assert_eq!(seeds(&world, id(&vm))[0]["agent"], json!(null));

    let blank = json!({ "disks": { "root": { "source": "blank", "size": 1 } } });
    let vm = node.create("empty", blank).await;
    assert!(why(&vm).1.contains("installer"), "{:?}", why(&vm));
    assert!(seeds(&world, id(&vm)).is_empty());
    drop(node);

    world.host.lack([Cap::VsockChannel]);
    let node = world.boot().await;
    let vm = with_system(&world, &node, "deaf", json!({ "cloudInit": {} })).await;
    assert!(why(&vm).1.contains("no channel"), "{:?}", why(&vm));
    assert_eq!(seeds(&world, id(&vm))[0]["agent"], json!(null));
}

/// It would take new host keys and lose its settings of the network, which nobody can bring back.
#[tokio::test]
async fn an_old_system_is_set_up_anew_only_if_somebody_says_so() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let vm = with_volume(&node, "kept", json!({})).await;
    assert!(seeds(&world, id(&vm)).is_empty());
    let (state, reason) = why(&vm);
    assert_eq!(state, AgentState::Starting, "its system may have one");
    assert!(reason.contains("berth installs none"), "{reason}");
    world.clock.pass(TOO_LONG);
    let vm = node.vm(id(&vm)).await;
    let (state, reason) = why(&vm);
    assert_eq!(state, AgentState::Absent);
    assert!(reason.contains("there before the VM"), "{reason}");
    assert!(reason.contains("`--agent on`"), "{reason}");
    world.clock.go_back(TOO_LONG);

    for (called, spec) in [
        ("asked", json!({ "agent": { "install": "on" } })),
        ("user", json!({ "cloudInit": {} })),
    ] {
        let vm = with_volume(&node, called, spec).await;
        assert_eq!(why(&vm).0, AgentState::Starting, "{called}");
        assert_eq!(seeds(&world, id(&vm))[0]["agent"], "/agent", "{called}");
    }
}

#[tokio::test]
async fn a_node_without_the_agent_makes_vms_and_says_so() {
    let world = World::new();
    let node = world.boot().await;
    // Its system may have run before, and would set itself up anew for nothing.
    let vm = with_volume(&node, "old", json!({ "agent": { "install": "on" } })).await;
    assert!(seeds(&world, id(&vm)).is_empty());
    let vm = with_system(&world, &node, "web", json!({ "cloudInit": {} })).await;
    assert_eq!(vm.status.phase, VmPhase::Running);
    assert!(why(&vm).1.contains("the node had none"), "{:?}", why(&vm));
    drop(node);

    // What a VM was made with does not change with its node.
    world.host.has_guest_agent();
    let node = world.boot().await;
    let change = json!({ "memory": { "mib": 256 } });
    let options = WriteOptions::default();
    let changed = node.patch(id(&vm), change, options).await.unwrap();
    assert!(why(&changed.object).1.contains("the node had none"));
    for seed in seeds(&world, id(&vm)) {
        assert_eq!(seed["agent"], json!(null));
    }
}

#[tokio::test]
async fn the_agent_is_decided_when_the_vm_is_made() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let vm = with_system(
        &world,
        &node,
        "web",
        json!({ "cloudInit": { "hostname": "a" } }),
    )
    .await;
    let vm = id(&vm);
    let patch = async |spec| node.patch(vm, spec, WriteOptions::default()).await;
    let off = json!({ "agent": { "install": "off" } });
    let refused = patch(off).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unprocessable);
    assert_eq!(refused.fields[0].path, "agent.install");
    patch(json!({ "agent": { "install": "on" } }))
        .await
        .unwrap();

    // The guest keeps its disk, or it could not install the agent any more.
    node.power(vm, PowerVerb::Stop).await;
    patch(json!({ "cloudInit": null })).await.unwrap();
    let seeds = seeds(&world, vm);
    assert_eq!(seeds.len(), 2);
    assert_eq!(seeds[1]["agent"], "/agent");
}

/// Such a guest has its host name from there as well.
#[tokio::test]
async fn a_new_name_reaches_a_guest_whose_disk_is_there_only_for_the_agent() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let vm = id(&with_system(&world, &node, "web", json!({})).await);
    let permit = node.on("vm.rename", vm).await;
    node.vms.rename(&permit, name("shop")).await.unwrap();
    let seeds = seeds(&world, vm);
    assert_eq!(seeds.len(), 2);
    assert_eq!(seeds[1]["metadata"]["name"], "shop");
    assert_eq!(seeds[1]["agent"], "/agent");
}

/// cloud-init sets a guest up again that finds data for it later.
#[tokio::test]
async fn a_vm_that_was_made_without_a_seed_gets_none_by_itself() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let disks = json!({
        "root": { "source": "blank", "size": 1, "bootOrder": 2 },
        "cd": { "source": { "volume": "cd" }, "bootOrder": 1 },
        "old": { "source": { "image": format!("sha256:{}", world.storage.add_image("old", 1)) } },
    });
    node.add_volume("cd", 1).await;
    let mut disks = disks;
    disks["cd"]["bootOrder"] = json!(3);
    let vm = id(&node.create("web", json!({ "disks": disks })).await);
    node.power(vm, PowerVerb::Stop).await;
    let from_cd = json!({ "disks": { "root": { "bootOrder": null }, "cd": { "bootOrder": 1 } } });
    let options = WriteOptions::default();
    let changed = node.patch(vm, from_cd, options).await.unwrap().object;
    assert!(changed.spec.has_system());
    assert!(seeds(&world, vm).is_empty());
    assert!(why(&changed).1.contains("installer"));
}

#[tokio::test]
async fn a_copy_has_the_agent_that_its_original_has() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    for (called, install, brings) in [("web", "on", json!("/agent")), ("db", "off", json!(null))] {
        let spec = json!({ "agent": { "install": install }, "cloudInit": {} });
        let vm = id(&with_system(&world, &node, called, spec).await);
        node.power(vm, PowerVerb::Stop).await;
        let permit = node.on_credentials("vm.clone", vm).await;
        let copy = node.a_clone(&format!("{called}-2"));
        let copy = node.copy(&permit, vm, copy).await.unwrap();
        assert_eq!(node.finished(&copy.operation).await.error, None);
        assert_eq!(seeds(&world, id(&copy.vm))[0]["agent"], brings);
    }
}

/// The original is still the machine that it was, and the copy is another one.
#[tokio::test]
async fn a_copy_of_an_old_system_is_set_up_anew() {
    let world = World::new();
    world.host.has_guest_agent();
    let node = world.boot().await;
    let original = with_volume(&node, "kept", json!({})).await;
    let vm = id(&original);
    assert!(seeds(&world, vm).is_empty());
    // It has no agent, and that is known from now on.
    let _proxy = Proxy::serve(&world, vm).await;
    world.host.ends_later(TOO_LONG);
    node.power(vm, PowerVerb::Stop).await;
    let permit = node.on_credentials("vm.clone", vm).await;
    let copy = node.copy(&permit, vm, node.a_clone("copy")).await.unwrap();
    assert_eq!(node.finished(&copy.operation).await.error, None);
    let copy = node.power(id(&copy.vm), PowerVerb::Start).await;
    assert_eq!(why(&copy).0, AgentState::Starting);
    let seeds = seeds(&world, id(&copy));
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0]["agent"], "/agent");
    assert_ne!(copy.status.nics[0].mac, original.status.nics[0].mac);
}

#[tokio::test]
async fn a_project_can_say_no_to_the_agent() {
    let world = World::new();
    world.host.has_guest_agent();
    let (node, fleet) = world.boot_in_fleet().await;
    let mut project = ProjectSpec::default();
    project.defaults.agent.install = Some(AgentInstall::Off);
    fleet.put("lab", &PolicySpec::Project(project));
    let made = async |called: &str, mut spec: Value| {
        spec["disks"] = system(&world);
        let mut body = create(called, spec);
        body["project"] = json!(name("lab"));
        let made = node.begin(node.new_id(), body).await;
        assert_eq!(node.finished(&made.operation).await.error, None);
        node.vm(id(&made.vm)).await
    };
    let vm = made("web", json!({})).await;
    let reason = "agent.install is off in the project lab";
    assert_eq!(why(&vm), (AgentState::Absent, reason));
    let vm = made("db", json!({ "agent": { "install": "on" } })).await;
    assert_eq!(why(&vm).0, AgentState::Starting);

    let forbid = json!({ "limits": { "agent": { "install": ["off"] } } });
    fleet.put(
        "fleet",
        &PolicySpec::Settings(serde_json::from_value(forbid).unwrap()),
    );
    let old = node.vm(id(&vm)).await;
    assert_eq!(why(&old).0, AgentState::Starting);
    assert!(old.status.conditions.is_empty(), "{old:?}");
    fleet.put("lab", &PolicySpec::Project(ProjectSpec::default()));
    let vm = made("new", json!({})).await;
    let reason = "the limits of the fleet allowed none when the VM was made";
    assert_eq!(why(&vm), (AgentState::Absent, reason));
}
