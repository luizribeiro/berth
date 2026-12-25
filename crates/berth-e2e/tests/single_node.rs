//! One node that is killed at the worst moments, and VMs that outlive it.
//!
//! They run without guests, so they show what berthd does with its records and its host, and not
//! that a VMM works.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    hash::{BuildHasher, Hasher, RandomState},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use berth_api::{
    CreateVm, DesiredPower, List, NoBody, NoPath, NoQuery, OpState, Operation, PatchVm, PowerQuery,
    ProblemCode, PutQuery, Vm, VmCreated, VmPath, ops,
};
use berth_client::ClientError;
use berth_e2e::Instance;
use berth_spec::VmPhase;
use berth_types::{Labels, Name, UnixMillis, VmId, VmRef};
use serde_json::{Value, json};

use common::{fails, fake, leaves_nothing, left_of_vms, ok, read, settled, spec_file};

const PATIENCE: Duration = Duration::from_secs(120);

fn new_id() -> VmId {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = UnixMillis(now.as_millis().try_into().unwrap());
    // The standard library has no other source of random numbers.
    let random = || RandomState::new().build_hasher().finish().to_le_bytes();
    let bytes = [random(), random()].concat();
    VmId::new(now, *bytes.first_chunk().unwrap())
}

fn create(id: VmId, name: &str, spec: Value) -> CreateVm {
    CreateVm {
        id: Some(id),
        name: name.parse().unwrap(),
        project: Name::default_project(),
        labels: Labels::default(),
        spec: serde_json::from_value(spec).unwrap(),
        pins: Default::default(),
    }
}

fn spec() -> Value {
    json!({
        "cpu": { "vcpus": 1 },
        "memory": { "mib": 256 },
        "disks": { "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "web" },
    })
}

fn path_of(vm: &str) -> VmPath {
    VmPath {
        vm: VmRef::Name(vm.parse().unwrap()),
    }
}

async fn send(node: &Instance, create: &CreateVm) -> Result<VmCreated, ClientError> {
    let client = node.client().await.unwrap();
    let (path, query) = (NoPath {}, NoQuery {});
    client
        .call(&ops::VM_CREATE, path, query, create.clone())
        .await
}

async fn finished(node: &Instance, operation: &Operation) -> Operation {
    let client = node.client().await.unwrap();
    let done = client.wait(operation, PATIENCE).await.unwrap();
    assert_eq!((done.state, &done.error), (OpState::Succeeded, &None));
    done
}

fn code(result: Result<VmCreated, ClientError>) -> ProblemCode {
    let error = result.unwrap_err();
    error.problem().unwrap_or_else(|| panic!("{error}")).code
}

/// Starts the daemon again, which then ends or waits at the fail point.
async fn restart_with(node: &mut Instance, failpoints: &str) {
    node.stop_daemon().await.unwrap();
    node.set_failpoints(failpoints);
    node.start_daemon().await.unwrap();
}

/// After the daemon ended itself.
async fn revive(node: &mut Instance) {
    node.kill_daemon().await.unwrap();
    node.set_failpoints("");
    node.start_daemon().await.unwrap();
}

async fn a_create_survives(node: &mut Instance, spec: &Value) {
    for point in [
        "create.after_reserve",
        "create.after_commit",
        "create.after_image",
        "create.after_volumes",
        "create.after_apply",
        "create.after_start",
    ] {
        restart_with(node, &format!("{point}=abort")).await;
        let create = create(new_id(), "web", spec.clone());
        let id = create.id.unwrap().to_string();
        // Whether the answer came first is chance.
        let _ = send(node, &create).await;
        revive(node).await;

        // The client did not hear whether it worked, so it asks again.
        let created = send(node, &create).await.unwrap();
        assert_eq!(created.vm.metadata.id, id, "{point}");
        finished(node, &created.operation).await;
        let vm = settled(node, &id, VmPhase::Running).await;
        let list: List<Vm> = read(node, &["vm", "list"]).await;
        assert_eq!(list.items.len(), 1, "{point}");
        assert!(vm.status.conditions.is_empty(), "{point}: {vm:?}");
        ok(node, &["vm", "delete", &id, "--force"]).await;
        assert_eq!(left_of_vms(node), Vec::<String>::new(), "{point}");
    }
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_create_survives_a_kill_at_every_point() {
    let mut node = fake().await;
    a_create_survives(&mut node, &spec()).await;
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_stop_goes_on_after_a_kill_and_holds() {
    let mut node = fake().await;
    ok(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    let spec = json!({ "memory": { "mib": 256 }, "runStrategy": "always" });
    let file = spec_file(&node, "other", &spec);
    ok(&node, &["vm", "create", "other", "--file", &file]).await;

    restart_with(&mut node, "stop.after_shutdown=abort").await;
    settled(&node, "web", VmPhase::Running).await;
    // The daemon ends before the operation does, and `berth vm stop` would wait for the next one.
    let client = node.client().await.unwrap();
    let query = PowerQuery::default();
    let _ = client
        .call(&ops::VM_STOP, path_of("web"), query, NoBody)
        .await;
    revive(&mut node).await;
    let down = settled(&node, "web", VmPhase::Stopped).await;
    assert_eq!(down.status.desired_power, DesiredPower::Stopped);

    // Both are down now, and only one of them should be.
    settled(&node, "other", VmPhase::Running).await;
    let down: Vm = read(&node, &["vm", "show", "web"]).await;
    assert_eq!(down.status.phase, VmPhase::Stopped);
    for vm in ["web", "other"] {
        ok(&node, &["vm", "delete", vm, "--force"]).await;
    }
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e"]
async fn an_id_makes_one_vm_for_one_request() {
    let node = fake().await;
    let first = create(new_id(), "web", spec());
    let created = send(&node, &first).await.unwrap();
    let again = send(&node, &first).await.unwrap();
    assert_eq!(again.vm.metadata.id, created.vm.metadata.id);
    assert_eq!(again.operation.id, created.operation.id);
    finished(&node, &created.operation).await;

    let other = create(first.id.unwrap(), "db", spec());
    assert_eq!(code(send(&node, &other).await), ProblemCode::AlreadyExists);
    let old = VmId::new(UnixMillis(1_700_000_000_000), [7; 10]);
    let old = create(old, "old", spec());
    assert_eq!(code(send(&node, &old).await), ProblemCode::Conflict);

    ok(&node, &["vm", "delete", "web", "--force"]).await;
    // Whoever kept the request must not bring the VM back.
    assert_eq!(code(send(&node, &first).await), ProblemCode::AlreadyExists);
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e"]
async fn two_instances_do_not_see_each_other() {
    let (attic, cellar) = (fake().await, fake().await);
    for node in [&attic, &cellar] {
        let file = spec_file(node, "web", &spec());
        ok(node, &["vm", "create", "web", "--file", &file]).await;
    }
    ok(&attic, &["vm", "delete", "web", "--force"]).await;
    let vm: Vm = read(&cellar, &["vm", "show", "web"]).await;
    assert_eq!(vm.status.phase, VmPhase::Running);
    ok(&cellar, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(attic).await;
    leaves_nothing(cellar).await;
}

#[tokio::test]
#[ignore = "e2e"]
async fn more_than_the_host_has_is_refused() {
    let node = fake().await;
    let args = ["vm", "create", "web", "--memory", "9000G"];
    let refused = fails(&node, &args, 1).await;
    assert!(refused.contains("memory"), "{refused}");
    let list: List<Vm> = read(&node, &["vm", "list"]).await;
    assert_eq!(list.items, []);
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e"]
async fn a_restart_brings_what_was_changed_before() {
    let node = fake().await;
    ok(&node, &["vm", "create", "web", "--memory", "256M"]).await;
    let client = node.client().await.unwrap();
    let patch = PatchVm {
        labels: None,
        spec: Some(json!({ "memory": { "mib": 512 } })),
    };
    let patched = client.call(&ops::VM_PATCH, path_of("web"), PutQuery::default(), patch);
    let pending = patched.await.unwrap().object;
    assert_eq!(pending.status.phase, VmPhase::Running);
    assert_eq!(pending.status.pending_restart, ["memory.mib"]);
    let query = PowerQuery::default();
    let restart = client.call(&ops::VM_RESTART, path_of("web"), query, NoBody);
    finished(&node, &restart.await.unwrap()).await;
    let vm = settled(&node, "web", VmPhase::Running).await;
    assert_eq!(vm.status.pending_restart, Vec::<String>::new());
    assert_ne!(vm.status.incarnation, pending.status.incarnation);
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
