//! One node that is killed at the worst moments, and VMs that outlive it.
//!
//! The tests named `guest_*` boot real guests. The others run without any, so they show what roostd
//! does with its records and its host, and not that a VMM works.
//! fixtures: debian-cloud-image guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    hash::{BuildHasher, Hasher, RandomState},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use roost_api::{
    CreateVm, DeleteVmQuery, DesiredPower, List, NoBody, NoPath, NoQuery, OpState, Operation,
    PatchVm, PowerQuery, ProblemCode, PutQuery, Vm, VmCreated, VmPath, ops,
};
use roost_client::ClientError;
use roost_e2e::{Instance, Target, fixture};
use roost_spec::VmPhase;
use roost_types::{Labels, Name, UnixMillis, VmId, VmRef};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use common::{fails, fake, leaves_nothing, left_of_vms, ok, read, settled, spec_file, start};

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

const CREATE_WEB: [&str; 7] = [
    "vm",
    "create",
    "web",
    "--memory",
    "256M",
    "--protected",
    "off",
];

fn spec() -> Value {
    json!({
        "protected": false,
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

async fn create_survives(node: &mut Instance, point: &str) {
    restart_with(node, &format!("{point}=abort")).await;
    // A live systemd instance owns unit templates even when it has no guests.
    let mut baseline = left_of_vms(node);
    baseline.sort();
    let create = create(new_id(), "web", spec());
    let id = create.id.unwrap().to_string();
    // Whether the answer came first is chance.
    let _ = send(node, &create).await;
    node.revive().await.unwrap();

    // The client did not hear whether it worked, so it asks again.
    let created = send(node, &create).await.unwrap();
    assert_eq!(created.vm.metadata.id, id, "{point}");
    finished(node, &created.operation).await;
    let vm = settled(node, &id, VmPhase::Running).await;
    let list: List<Vm> = read(node, &["vm", "list"]).await;
    assert_eq!(list.items.len(), 1, "{point}");
    assert!(vm.status.conditions.is_empty(), "{point}: {vm:?}");
    ok(node, &["vm", "delete", &id, "--force"]).await;
    let mut after = left_of_vms(node);
    after.sort();
    assert_eq!(after, baseline, "{point}");
}

#[tokio::test]
#[ignore = "e2e; shows vm.create on fake-x86_64"]
async fn a_create_survives_a_kill_before_start() {
    let mut node = fake().await;
    for point in [
        "create.after_reserve",
        "create.after_commit",
        "create.after_image",
        "create.after_volumes",
        "create.after_apply",
    ] {
        create_survives(&mut node, point).await;
    }
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.create on kvm-x86_64 when roost-bundle"]
async fn guest_create_survives_a_kill_after_start() {
    // Only a real unit can survive the daemon that started it.
    let mut node = start(Target::Qemu).await;
    create_survives(&mut node, "create.after_start").await;
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.stop on fake-x86_64"]
async fn a_stop_goes_on_after_a_kill_and_holds() {
    let mut node = fake().await;
    ok(&node, &CREATE_WEB).await;
    let spec = json!({
        "memory": { "mib": 256 }, "runStrategy": "always", "protected": false,
    });
    let file = spec_file(&node, "other", &spec);
    ok(&node, &["vm", "create", "other", "--file", &file]).await;

    restart_with(&mut node, "stop.after_shutdown=abort").await;
    settled(&node, "web", VmPhase::Running).await;
    // The daemon ends before the operation does, and `roost vm stop` would wait for the next one.
    let client = node.client().await.unwrap();
    let query = PowerQuery::default();
    let _ = client
        .call(&ops::VM_STOP, path_of("web"), query, NoBody)
        .await;
    node.revive().await.unwrap();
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
#[ignore = "e2e; shows vm.create on fake-x86_64; refuses vm.create on fake-x86_64"]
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
#[ignore = "e2e; shows vm.create vm.show on fake-x86_64"]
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
#[ignore = "e2e; refuses vm.create on fake-x86_64"]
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
#[ignore = "e2e; shows vm.patch vm.restart on fake-x86_64"]
async fn a_restart_brings_what_was_changed_before() {
    let node = fake().await;
    ok(&node, &CREATE_WEB).await;
    let client = node.client().await.unwrap();
    let patch = PatchVm {
        switch_backend: None,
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

/// It has no agent that could be asked for the boot id.
const TELL_BOOT_ID: &str = "#cloud-config\nbootcmd:\n\
     - echo roost-test-boot-id=$(cat /proc/sys/kernel/random/boot_id) > /dev/ttyS0\n";

/// Boots a guest and returns the id of its VM.
async fn boot(node: &Instance, image: &str, extra: Value) -> VmId {
    let file = fixture(image);
    let import = ["image", "import", image, file.to_str().unwrap()];
    ok(node, &[&import[..], &["--format", "qcow2"]].concat()).await;
    let mut spec = json!({
        "cpu": { "vcpus": 2 },
        "memory": { "mib": 1024 },
        "disks": { "root": { "source": { "image": image }, "size": 10, "bootOrder": 1 } },
        "nics": { "lan": {} },
        "cloudInit": { "hostname": "web" },
        // What works without one is tested here, and with the one that the guest image brings.
        "agent": { "install": "off" },
        "runStrategy": "always",
        "protected": false,
    });
    for (field, value) in extra.as_object().unwrap() {
        spec[field] = value.clone();
    }
    let file = spec_file(node, image, &spec);
    let vm: Vm = read(node, &["vm", "create", "web", "--file", &file]).await;
    vm.metadata.id.parse().unwrap()
}

async fn boots_stops_and_outlives_roostd(image: &str, extra: Value) {
    let mut node = start(Target::Qemu).await;
    let vm = boot(&node, image, extra).await;
    node.wait_console(&vm, "login:").await.unwrap();
    let boot_id = node.boot_id(&vm).await.unwrap();
    node.kill_daemon().await.unwrap();
    node.start_daemon().await.unwrap();
    assert_eq!(node.boot_id(&vm).await.unwrap(), boot_id);

    let stopped: Vm = read(&node, &["vm", "stop", "web"]).await;
    assert_eq!(stopped.status.phase, VmPhase::Stopped);
    let stop = stopped.status.last_stop.unwrap();
    assert_eq!(stop.reason.to_string(), "requested", "{}", stop.detail);
    ok(&node, &["vm", "start", "web"]).await;
    node.wait_console(&vm, "login:").await.unwrap();
    assert_ne!(node.boot_id(&vm).await.unwrap(), boot_id);
    ok(&node, &["vm", "delete", "web"]).await;
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows lifecycle.readopt boot.cloud-init vm.stop vm.start on kvm-x86_64"]
async fn guest_debian_boots_stops_and_outlives_roostd() {
    let extra = json!({ "cloudInit": { "hostname": "web", "userData": TELL_BOOT_ID } });
    boots_stops_and_outlives_roostd("debian-cloud-image", extra).await;
}

#[tokio::test]
#[ignore = "e2e; shows lifecycle.readopt vm.stop vm.start on kvm-x86_64"]
async fn guest_with_an_agent_boots_stops_and_outlives_roostd() {
    boots_stops_and_outlives_roostd("guest-image", json!({})).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.exec agent.exec on kvm-x86_64"]
async fn guest_with_an_agent_lets_the_keys_of_its_spec_in() {
    let node = start(Target::Qemu).await;
    let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRoostTestKeyThatNobodyHasTheOtherHalfOf";
    let extra = json!({ "cloudInit": { "sshAuthorizedKeys": [key] } });
    let vm = boot(&node, "guest-image", extra).await;
    node.wait_console(&vm, "login:").await.unwrap();
    let look = "until test -e /run/roost-guest/ssh/root; do sleep 0.1; done; cat /run/roost-guest/ssh/root";
    let look = ["vm", "exec", "web", "--", "timeout", "30", "sh", "-c", look];
    assert_eq!(ok(&node, &look).await.trim(), key);

    // They are in memory, and only the guest knows that it starts again.
    let boot_id = node.boot_id(&vm).await.unwrap();
    let restart = ["vm", "exec", "web", "--", "systemctl", "reboot"];
    // The guest may be gone before it says how that went.
    node.roost(&restart).await.unwrap();
    let is_back = async {
        while !matches!(node.boot_id(&vm).await, Ok(now) if now != boot_id) {
            sleep(Duration::from_millis(200)).await;
        }
    };
    timeout(PATIENCE, is_back).await.unwrap();
    assert_eq!(ok(&node, &look).await.trim(), key);
    ok(&node, &["vm", "delete", "web"]).await;
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.clone boot.cloud-init on kvm-x86_64"]
async fn guest_copy_has_a_name_of_its_own() {
    let node = start(Target::Qemu).await;
    let file = fixture("debian-cloud-image");
    let import = ["image", "import", "debian", file.to_str().unwrap()];
    ok(&node, &[&import[..], &["--format", "qcow2"]].concat()).await;
    let options = ["--image", "debian", "--memory", "1G", "--protected", "off"];
    let create = [&["vm", "create", "first"][..], &options].concat();
    let first: Vm = read(&node, &create).await;
    let id = |vm: &Vm| vm.metadata.id.parse().unwrap();
    node.wait_console(&id(&first), "first login:")
        .await
        .unwrap();

    ok(&node, &["vm", "stop", "first"]).await;
    let second: Vm = read(&node, &["vm", "clone", "first", "second"]).await;
    ok(&node, &["vm", "start", "second"]).await;
    let greets = node.wait_console(&id(&second), "second login:").await;
    greets.unwrap();
    for vm in ["first", "second"] {
        ok(&node, &["vm", "delete", vm, "--force"]).await;
    }
    leaves_nothing(node).await;
}

#[tokio::test]
#[ignore = "e2e; shows vm.stop vm.delete on kvm-x86_64"]
async fn guest_that_ignores_the_power_button_is_stopped_in_time() {
    let node = start(Target::Qemu).await;
    let user_data = "#cloud-config\nruncmd:\n\
         - mkdir -p /etc/systemd/logind.conf.d\n\
         - printf '[Login]\\nHandlePowerKey=ignore\\n' > /etc/systemd/logind.conf.d/key.conf\n\
         - systemctl restart systemd-logind\n\
         - echo deaf > /dev/ttyS0\n";
    let extra = json!({
        "cloudInit": { "hostname": "web", "userData": user_data },
        "stop": { "gracefulTimeoutSeconds": 10 },
    });
    let vm = boot(&node, "debian-cloud-image", extra).await;
    node.wait_console(&vm, "deaf").await.unwrap();
    let since = std::time::Instant::now();
    let stopped: Vm = read(&node, &["vm", "stop", "web"]).await;
    assert!(since.elapsed() >= Duration::from_secs(10));
    let stop = stopped.status.last_stop.unwrap();
    assert_eq!(stop.reason.to_string(), "forced", "{}", stop.detail);
    let client = node.client().await.unwrap();
    let path = VmPath { vm: VmRef::Id(vm) };
    let query = DeleteVmQuery::default();
    let operation = client.call(&ops::VM_DELETE, path, query, NoBody).await;
    finished(&node, &operation.unwrap()).await;
    leaves_nothing(node).await;
}

/// Services of the host that nobody but the host itself should reach, all on one port.
fn loopback_services() -> (u16, Vec<TcpListener>, Vec<UdpSocket>) {
    let addresses: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    let open = || {
        let first = TcpListener::bind((addresses[0], 0))?;
        let port = first.local_addr()?.port();
        let second = TcpListener::bind((addresses[1], port))?;
        let datagrams: Vec<_> = addresses
            .iter()
            .map(|address| UdpSocket::bind((*address, port)))
            .collect::<io::Result<_>>()?;
        io::Result::Ok((port, vec![first, second], datagrams))
    };
    // Somebody may use the port for something else.
    let (port, connections, datagrams) = (0..20).find_map(|_| open().ok()).unwrap();
    for listener in &connections {
        listener.set_nonblocking(true).unwrap();
    }
    for socket in &datagrams {
        socket.set_nonblocking(true).unwrap();
    }
    (port, connections, datagrams)
}

/// `roost-conformance` tries more addresses, without a guest and away from the host's own network.
#[tokio::test]
#[ignore = "e2e; shows net.reach-lan on kvm-x86_64"]
async fn guest_cannot_reach_the_loopback_of_its_host() {
    let (port, connections, datagrams) = loopback_services();
    let node = start(Target::Qemu).await;
    let script = include_str!("guest/loopback.py").replace("PORT", &port.to_string());
    let extra = json!({ "cloudInit": { "hostname": "web", "userData": script } });
    let vm = boot(&node, "debian-cloud-image", extra).await;
    node.wait_console(&vm, "roost-test-sent").await.unwrap();
    for listener in connections {
        let heard = listener.accept().map(|(_, from)| from);
        assert!(heard.is_err(), "a connection to {listener:?}: {heard:?}");
    }
    for socket in datagrams {
        let heard = socket.recv_from(&mut [0; 64]);
        assert!(heard.is_err(), "a datagram to {socket:?}: {heard:?}");
    }
    let connected = "roost-test-still-connected";
    node.wait_console(&vm, connected).await.unwrap();
    // roostd warns about a passt that it does not trust with this.
    assert!(!node.log().contains("passt"), "{}", node.log());
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
