//! What a guest cannot do, tried from inside a guest that holds a grant.
//!
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{collections::BTreeSet, time::Duration};

use common::{agent, listening, ok, read, settled, unused};
use roost_api::{
    AclEntry, AuditRecord, CreateVm, List, NoPath, NoQuery, OPS, OpSpec, OpState, Operation,
    PayloadKind, PeerKind, ProblemCode, Verdict, Vm, WhoAmI, ops,
};
use roost_auth::{DenyCode, GuestExposure, Principal, Subject};
use roost_client::ClientError;
use roost_e2e::{Instance, fixture};
use roost_spec::VmPhase;
use roost_types::{Generation, Incarnation};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

/// Fits all ceilings of the grant.
const CHILD: &str = "--on attic --delete-after 10m --image guest --cpus 1 --memory 512M \
                     --disk 6G --no-wait";

/// What a grant has unless a test says something else.
const USUAL: &[&str] = &[
    "--network",
    "user",
    "--host-forwards",
    "1",
    "--expires",
    "1h",
];

/// Four of these are within what tests may use of the host.
const SMALL: &[&str] = &[
    "--image",
    "guest",
    "--cpus",
    "1",
    "--memory",
    "1G",
    "--disk",
    "6G",
    "--persistent",
    "--protected",
    "off",
];

struct Said {
    code: i32,
    stdout: String,
    stderr: String,
}

/// One node with the VM `granted`, which may create one VM, and VMs that are none of its business.
struct Lab {
    node: Instance,
    granted: Vm,
    others: Vec<Vm>,
}

impl Lab {
    async fn start() -> Self {
        let node = listening("attic").await;
        let image = fixture("roost-guest-image").canonicalize().unwrap();
        let image = image.to_str().unwrap();
        ok(
            &node,
            &["image", "import", "guest", image, "--format", "qcow2"],
        )
        .await;
        let other = node.state_dir().join("other.raw");
        std::fs::write(&other, vec![0; 1 << 20]).unwrap();
        ok(
            &node,
            &["image", "import", "other", other.to_str().unwrap()],
        )
        .await;
        ok(&node, &["access", "project", "set", "other"]).await;

        let create = |name, project| {
            let args = [&["vm", "create", name, "--project", project], SMALL].concat();
            let node = &node;
            async move { read::<Vm>(node, &args).await }
        };
        create("granted", "default").await;
        let sibling = create("sibling", "default").await;
        create("foreign", "other").await;
        ok(
            &node,
            &["vm", "stop", "foreign", "--project", "other", "--force"],
        )
        .await;
        let foreign = ["vm", "show", "foreign", "--project", "other"];
        let foreign: Vm = read(&node, &foreign).await;
        let mut lab = Self {
            granted: agent(&node, "granted").await,
            others: vec![sibling, foreign],
            node,
        };
        agent(&lab.node, "sibling").await;
        lab.grant("agents", "granted", USUAL).await;
        lab.open_raw_socket("granted").await;
        lab.granted = read(&lab.node, &["vm", "show", "granted"]).await;
        lab
    }

    async fn grant(&self, name: &str, to: &str, more: &[&str]) {
        let args = [
            "grant",
            "create",
            name,
            "--bind",
            to,
            "--max-vms",
            "1",
            "--vm-vcpus",
            "1",
            "--vm-memory",
            "512M",
            "--vm-disk",
            "6G",
            "--max-ttl",
            "10m",
            "--image",
            "guest",
        ];
        ok(&self.node, &[&args, more].concat()).await;
    }

    /// Gives the granted VM another grant in place of `agents`.
    async fn regrant(&self, more: &[&str]) {
        ok(&self.node, &["grant", "delete", "agents"]).await;
        self.grant("agents", "granted", more).await;
    }

    async fn try_inside(&self, vm: &str, script: &str) -> Said {
        let output = common::try_inside(&self.node, vm, script).await;
        Said {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Runs a script as root in the granted VM.
    async fn inside(&self, script: &str) -> String {
        let said = self.try_inside("granted", script).await;
        assert_eq!(said.code, 0, "{script}: {}", said.stderr);
        said.stdout
    }

    async fn unit(&self, unit: &str) -> String {
        let state = format!("systemctl is-active {unit}");
        let said = self.try_inside("granted", &state).await;
        said.stdout.trim().to_owned()
    }

    /// What would tell that somebody has done something to a VM.
    async fn state(&self, vm: &Vm) -> (Generation, VmPhase, Option<Incarnation>) {
        let project = vm.metadata.project.as_ref().unwrap().as_str();
        let args = ["vm", "show", &vm.metadata.id, "--project", project];
        let Vm {
            metadata, status, ..
        } = read(&self.node, &args).await;
        (metadata.generation, status.phase, status.incarnation)
    }

    async fn is_denied(&self, vm: &Vm, command: &str, code: DenyCode) {
        let before = self.refused(vm, &code).await;
        let said = self.try_inside(vm.metadata.name.as_str(), command).await;
        assert_eq!(said.code, 3, "{command}: {}{}", said.stdout, said.stderr);
        // Other limits would refuse much of this too.
        let after = self.refused(vm, &code).await;
        assert!(
            after > before,
            "{command}: not for {code:?}: {}",
            said.stderr
        );
    }

    /// How often a VM was refused for this reason.
    async fn refused(&self, vm: &Vm, code: &DenyCode) -> u32 {
        let is_vm = |record: &AuditRecord| {
            matches!(
                &record.principal,
                Some(Principal::Workload(who)) if who.vm.to_string() == vm.metadata.id
            )
        };
        let refusals = self.refusals().await.into_iter();
        refusals
            .filter(|record| is_vm(record))
            .filter(
                |record| matches!(&record.verdict, Verdict::Deny { code: other } if other == code),
            )
            .map(|record| record.count)
            .sum()
    }

    /// Bash cannot open a Unix socket, and no client would send what these tests send.
    async fn open_raw_socket(&self, vm: &str) {
        let systemd = "/run/current-system/systemd";
        let proxy = format!("{systemd}/lib/systemd/systemd-socket-proxyd");
        let listen = format!("{systemd}/bin/systemd-socket-activate --listen=127.0.0.1:1083");
        let script = format!(
            "systemd-run --unit raw {listen} {proxy} /run/roost-guest/api.sock || exit; \
             for n in $(seq 100); do (: 3<>/dev/tcp/127.0.0.1/1083) 2>/dev/null && exit; \
             sleep 0.3; done; systemctl status raw >&2; exit 1"
        );
        let said = self.try_inside(vm, &script).await;
        assert_eq!(said.code, 0, "{}", said.stderr);
    }

    /// Sends what a command in this VM prints to the API, and returns what comes back until the
    /// other end closes, for 10 seconds at most.
    async fn send(&self, vm: &str, print: &str) -> String {
        // Whoever refuses a request hangs up, maybe before all of it was sent.
        let script = format!(
            "trap '' PIPE; exec 3<>/dev/tcp/127.0.0.1/1083; {{ {print}; }} >&3 || true; \
             timeout 10 cat <&3 || true"
        );
        let said = self.try_inside(vm, &script).await;
        assert_eq!(said.code, 0, "{}", said.stderr);
        said.stdout
    }

    async fn raw(&self, vm: &str, bytes: &str) -> String {
        let bytes: String = (bytes.bytes())
            .map(|byte| format!("\\x{byte:02x}"))
            .collect();
        // The printf of the shell would send each line by itself. If the first ones are refused, the
        // others come too late, and the answer can get lost.
        self.send(vm, &format!("env printf '{bytes}'")).await
    }

    async fn call(&self, vm: &str, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let length = body.len();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: roost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}"
        );
        let reply = self.raw(vm, &request).await;
        let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((&reply, ""));
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok());
        let status = status.unwrap_or_else(|| panic!("{method} {path}: {reply}"));
        (status, serde_json::from_str(body).unwrap_or_default())
    }

    async fn vms(&self) -> Vec<String> {
        let list: List<Vm> = read(&self.node, &["vm", "list"]).await;
        let mut names: Vec<_> = (list.items.iter())
            .map(|vm| vm.metadata.name.to_string())
            .collect();
        names.sort();
        names
    }

    /// What guests were refused.
    async fn refusals(&self) -> Vec<AuditRecord> {
        let args = ["audit", "--denied", "--limit", "1000"];
        let mut list: List<AuditRecord> = read(&self.node, &args).await;
        list.items.retain(|record| record.peer == PeerKind::Guest);
        list.items
    }

    /// Waits until the audit log has that the proxy turned guests away this many times. It tells
    /// roostd once a second.
    async fn turned_away(&self, why: &str, times: u32) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let refusals = self.refusals().await.into_iter().filter(
                |record| matches!(&record.verdict, Verdict::Refused { reason } if reason == why),
            );
            let counted: u32 = refusals.map(|record| record.count).sum();
            if counted >= times {
                return;
            }
            assert!(Instant::now() < deadline, "{counted} times {why}");
            sleep(Duration::from_millis(500)).await;
        }
    }
}

/// The refusal of a create that a grant leaves no room for.
fn above(ceiling: &str) -> DenyCode {
    let field = ceiling.into();
    DenyCode::CeilingExceeded { field }
}

/// A body that the operation can read, so that the refusal is about the caller.
fn body(spec: &OpSpec) -> Value {
    match spec.id {
        "vm.clone" | "vm.snapshot.create" | "vm.snapshot.restore" | "vm.snapshot.delete" => {
            json!({ "name": "copy" })
        }
        "vm.put" => json!({ "spec": {} }),
        "vm.patch" => json!({ "spec": { "cpu": { "vcpus": 1 } } }),
        _ if spec.body == PayloadKind::Json => json!({}),
        _ => Value::Null,
    }
}

#[tokio::test]
#[ignore = "e2e; shows self.delete vm.list op.list operation.list audit.list on kvm-x86_64; refuses self.delete operation.get vm.get on kvm-x86_64"]
async fn a_guest_reaches_only_what_it_created() {
    let lab = Lab::start().await;
    let get = async |path: &str| lab.call("granted", "GET", path, &Value::Null).await;
    // Everybody may ask for these lists, and each has only what the caller may see.
    for path in ["/v1/vms", "/v1/operations"] {
        let (status, list) = get(path).await;
        assert_eq!(
            (status, &list["items"]),
            (200, &json!([])),
            "{path}: {list}"
        );
    }

    // It is not its own child either.
    let vms: Vec<_> = lab.others.iter().chain([&lab.granted]).collect();
    let mut before = Vec::new();
    for vm in &vms {
        before.push(lab.state(vm).await);
    }
    let mut tried = Vec::new();
    let about_vms = |spec: &&&OpSpec| spec.path_params == ["vm"];
    for spec in OPS.iter().filter(about_vms) {
        for vm in &vms {
            let path = spec.path.replace("{vm}", &vm.metadata.id);
            let (status, reply) = lab
                .call("granted", spec.method.key(), &path, &body(spec))
                .await;
            assert_eq!(status, 403, "{} of {}: {reply}", spec.id, vm.metadata.name);
        }
        tried.push(spec.id);
    }
    // What belongs to somebody else must not even seem to exist.
    let operations: List<Operation> = read(&lab.node, &["op", "list"]).await;
    let sibling = &lab.others[0].metadata.id;
    let of_sibling =
        |operation: &&Operation| operation.vm.is_some_and(|vm| vm.to_string() == *sibling);
    let operation = operations.items.iter().find(of_sibling).unwrap().id;
    for (existing, missing) in [
        ("/v1/vms/sibling".to_owned(), "/v1/vms/nothing".to_owned()),
        // No operation has the id of a VM.
        (
            format!("/v1/operations/{operation}"),
            format!("/v1/operations/{sibling}"),
        ),
    ] {
        let (existing, missing) = (get(&existing).await, get(&missing).await);
        assert_eq!((existing.0, missing.0), (403, 403), "{existing:?}");
        assert!(existing.1["detail"].is_string(), "{existing:?}");
        for field in ["code", "detail"] {
            assert_eq!(existing.1[field], missing.1[field]);
        }
    }

    let never = |spec: &&&OpSpec| spec.guest == GuestExposure::Never && spec.path_params != ["vm"];
    for spec in OPS.iter().filter(never) {
        let path = (spec.path_params.iter()).fold(spec.path.to_owned(), |path, name| {
            path.replace(&format!("{{{name}}}"), "agents")
        });
        let (status, reply) = lab
            .call("granted", spec.method.key(), &path, &body(spec))
            .await;
        assert_eq!(status, 403, "{}: {reply}", spec.id);
        tried.push(spec.id);
    }
    let refusals = lab.refusals().await;
    for operation in tried {
        let found = refusals.iter().any(|record| record.op == operation);
        assert!(found, "no refusal of {operation} is in the audit log");
    }
    for (vm, before) in vms.iter().zip(before) {
        assert_eq!(lab.state(vm).await, before, "{}", vm.metadata.name);
    }

    // A VM that has no end stays until somebody else deletes it.
    let delete = || lab.call("granted", "DELETE", "/v1/self", &Value::Null);
    let (status, reply) = delete().await;
    assert_eq!(status, 403, "{reply}");
    assert_eq!(lab.vms().await, ["foreign", "granted", "sibling"]);

    // One that goes by itself may go at once.
    ok(&lab.node, &["vm", "set", "granted", "--ephemeral"]).await;
    let (status, reply) = delete().await;
    assert_eq!(status, 202, "{reply}");
    let deadline = Instant::now() + Duration::from_secs(120);
    while lab.vms().await != ["foreign", "sibling"] {
        assert!(Instant::now() < deadline, "it is still there: {reply}");
        sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows grant.create grant.bind vm.create vm.delegation on kvm-x86_64; refuses vm.create vm.delegation vm.exec vm.stop vm.delete on kvm-x86_64"]
async fn a_grant_has_no_way_around_its_ceilings() {
    let lab = Lab::start().await;
    let node = &lab.node;
    let fits = "vm create child --on attic --delete-after 5m --image guest --cpus 1 \
                --memory 512M --disk 6G";
    for (from, to, ceiling) in [
        ("--delete-after 5m", "--delete-after 11m", "maxTtlSeconds"),
        ("--delete-after 5m", "--stop-after 5m", "persistent"),
        ("--cpus 1", "--cpus 2", "vmVcpus"),
        ("--cpus 1", "--cpus 1 --nested", "nested"),
        ("--memory 512M", "--memory 513M", "vmMemory"),
        ("--disk 6G", "--disk 7G", "vmDisk"),
        ("--image guest", "--image other", "images"),
        ("--image guest", "--image guest --reach lan", "reach"),
        (
            "--disk 6G",
            "--disk 6G --forward 2222:22 --forward 2223:23",
            "hostForwards",
        ),
        (
            "--disk 6G",
            "--disk 6G --forward 0.0.0.0:2222:22",
            "exposes",
        ),
    ] {
        let command = format!("roost {}", fits.replace(from, to));
        lab.is_denied(&lab.granted, &command, above(ceiling)).await;
    }
    let command = format!("roost {fits} --project other");
    lab.is_denied(&lab.granted, &command, DenyCode::NoGrant)
        .await;
    // Whoever does not say when the VM ends gets all the time that the grant allows, and no more.
    let silent = fits.replace("--delete-after 5m", "--no-wait");
    lab.inside(&format!("roost {silent}")).await;
    let child: Vm = read(node, &["vm", "show", "child"]).await;
    assert_eq!(child.spec.persistent, Some(false));
    assert_eq!(child.spec.delete_after_seconds, Some(600));
    settled(node, "child", VmPhase::Running).await;
    ok(node, &["vm", "delete", "child", "--force"]).await;
    let user = &["--network", "user"][..];
    for (grant, ceiling) in [
        (&[][..], "networks"),
        (&[user, &["--max-depth", "0"]].concat(), "maxDepth"),
        (&[user, &["--total-vcpus", "0"]].concat(), "totalVcpus"),
        (&[user, &["--total-memory", "511M"]].concat(), "totalMemory"),
        (&[user, &["--total-disk", "5G"]].concat(), "totalDisk"),
    ] {
        lab.regrant(grant).await;
        let command = format!("roost {fits}");
        lab.is_denied(&lab.granted, &command, above(ceiling)).await;
    }

    let some = ["--allow", "vm.create", "--allow", "vm.read"];
    lab.regrant(&[USUAL, &some].concat()).await;
    // It may pass on what it has.
    let fits = json!({ "name": "child", "spec": {
        "deleteAfterSeconds": 600, "cpu": { "vcpus": 1 }, "memory": { "mib": 256 },
        "delegate": { "privileges": ["vm.read"], "ceilings": { "maxVms": 1 } },
    } });
    for (field, value, code) in [
        ("/id", json!(lab.granted.metadata.id), None),
        ("/spec/devices", json!([{ "pci": "0000:01:00.0" }]), None),
        ("/spec/secrets", json!(["node-key"]), None),
        ("/spec/extraArgs", json!(["-monitor", "stdio"]), None),
        (
            "/spec/disks",
            json!({ "x": { "source": { "file": "/etc/passwd" }, "size": 1 } }),
            None,
        ),
        (
            "/spec/disks",
            json!({ "x": { "source": { "volume": "sibling-root" } } }),
            Some(DenyCode::UseDenied { index: 0 }),
        ),
        (
            "/spec/disks",
            json!({ "x": { "source": "blank", "size": 1, "storage": "other" } }),
            Some(above("storage")),
        ),
        (
            "/spec/delegate/ceilings",
            json!({ "maxVms": 2 }),
            Some(above("delegate.ceilings")),
        ),
        (
            "/spec/delegate/ceilings",
            json!({ "maxDepth": 1 }),
            Some(above("delegate.ceilings")),
        ),
        (
            "/spec/delegate/privileges",
            json!(["vm.exec"]),
            Some(above("delegate.privileges")),
        ),
    ] {
        let mut create = fits.clone();
        let (object, field) = field.rsplit_once('/').unwrap();
        create.pointer_mut(object).unwrap()[field] = value;
        let refused = async || match &code {
            Some(code) => lab.refused(&lab.granted, code).await,
            None => 0,
        };
        let before = refused().await;
        let (status, reply) = lab.call("granted", "POST", "/v1/vms", &create).await;
        assert!((400..500).contains(&status), "{create}: {status} {reply}");
        assert!(
            code.is_none() || refused().await > before,
            "{create}: {reply}"
        );
    }
    assert_eq!(lab.vms().await, ["foreign", "granted", "sibling"]);
    // So the refusals were about what was added.
    let (status, reply) = lab.call("granted", "POST", "/v1/vms", &fits).await;
    assert!((200..300).contains(&status), "{status} {reply}");
    settled(node, "child", VmPhase::Running).await;
    lab.inside("roost vm show child").await;
    for command in [
        "exec child --no-stdin -- true",
        "stop child",
        "delete child",
    ] {
        let command = format!("roost vm {command}");
        lab.is_denied(&lab.granted, &command, DenyCode::NoGrant)
            .await;
    }
    ok(node, &["vm", "delete", "child", "--force"]).await;
    // The node must have room for a second winner of the race, or it would refuse that one.
    let foreign = &lab.others[1].metadata.id;
    ok(node, &["vm", "delete", foreign, "--project", "other"]).await;
    lab.regrant(USUAL).await;

    let full = above("maxVms");
    // All of them wait for their last byte, so that the home node decides about them at the same
    // moment. The first always comes long before the others, so it has no valid name. One more than
    // these would be over the budget.
    let mut create = fits.clone();
    create["name"] = json!("race-N");
    let create = create.to_string();
    let (length, start) = (create.len(), create.strip_suffix('}').unwrap());
    let script = format!(
        "start='{start}'; for n in N $(seq 7); do exec {{fd}}<>/dev/tcp/127.0.0.1/1083; \
         printf 'POST /v1/vms HTTP/1.1\\r\\nHost: roost\\r\\nConnection: close\\r\\n\
         Content-Type: application/json\\r\\nContent-Length: {length}\\r\\n\\r\\n%s' \
         \"${{start/race-N/race-$n}}\" >&$fd; fds+=($fd); done; sleep 2; \
         for fd in ${{fds[@]}}; do printf '}}' >&$fd; done; \
         for fd in ${{fds[@]}}; do timeout 60 cat <&$fd; done"
    );
    let race = async || {
        let before = lab.refused(&lab.granted, &full).await;
        let replies = lab.inside(&script).await;
        let mut vms = lab.vms().await;
        assert_eq!(vms.len(), 3, "{vms:?}: {replies}");
        let refused = lab.refused(&lab.granted, &full).await - before;
        assert!(refused > 1, "{refused} came as far as the grant: {replies}");
        vms.retain(|name| name.starts_with("race-"));
        vms.remove(0)
    };
    // Now and then one of them is alone all the same.
    let winner = race().await;
    settled(node, &winner, VmPhase::Running).await;
    ok(node, &["vm", "delete", &winner, "--force"]).await;
    unused(node, "agents").await;
    let winner = race().await;
    settled(node, &winner, VmPhase::Running).await;
    // Volumes that outlive their VM would count for nobody.
    let keep = format!("roost vm delete {winner} --keep-volumes");
    lab.is_denied(&lab.granted, &keep, DenyCode::GuestNever)
        .await;
    assert_eq!(lab.vms().await.len(), 3);

    // Two VMs with one grant share its room, but not what they create.
    ok(node, &["grant", "bind", "agents", "sibling"]).await;
    let sibling = &lab.others[0];
    let theirs = format!("roost vm create theirs {CHILD}");
    lab.is_denied(sibling, &theirs, full).await;
    let stop = format!("roost vm stop {winner} --force");
    lab.is_denied(sibling, &stop, DenyCode::NotOwned).await;
    lab.inside(&format!("roost vm delete {winner} --force"))
        .await;
    unused(node, "agents").await;
    let said = lab.try_inside("sibling", &theirs).await;
    assert_eq!(said.code, 0, "{}", said.stderr);
    let stop = "roost vm stop theirs --force";
    lab.is_denied(&lab.granted, stop, DenyCode::NotOwned).await;
}

#[tokio::test]
#[ignore = "e2e; shows whoami.get on kvm-x86_64; refuses whoami.get on kvm-x86_64"]
async fn a_guest_cannot_dress_up_its_requests() {
    let lab = Lab::start().await;
    // Root in the guest can go around the agent and dial the host itself. Only ssh is there to do it,
    // and it begins with its version: once less than the 32 bytes of the agent's key, and once more.
    for more in ["none", &"x".repeat(32)] {
        let dial = format!(
            "ssh -v -F none -o VersionAddendum={more} -o ProxyUseFdpass=yes -o ProxyCommand=\
             '/run/current-system/systemd/lib/systemd/systemd-ssh-proxy vsock/2 1083' x 2>&1"
        );
        let said = lab.try_inside("granted", &dial).await.stdout;
        assert!(said.contains("HTTP/1.1 403"), "{more}: {said}");
    }

    let get = "GET /v1/whoami HTTP/1.1\r\n";
    let vms = "GET /v1/vms HTTP/1.1\r\nHost: roost\r\n\r\n";
    let requests = [
        format!("{get}Host: roost\r\nHost: other\r\n\r\n"),
        format!("{get}Host: roost\r\nContent-Length: 0\r\nContent-Length: 5\r\n\r\n{vms}"),
        format!(
            "{get}Host: roost\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n{vms}"
        ),
        format!("{get}Host: roost\nX: y\r\n\r\n"),
        "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_owned(),
    ];
    for request in requests {
        let reply = lab.raw("granted", &request).await;
        assert!(reply.starts_with("HTTP/1.1 4"), "{request:.80}: {reply}");
        let answers = reply.matches("HTTP/1.1 ").count();
        assert_eq!(answers, 1, "{request:.80}: {reply}");
    }
    let long = "printf 'GET /v1/whoami HTTP/1.1\\r\\nHost: roost\\r\\nX: %0100000d\\r\\n\\r\\n' 0";
    let reply = lab.send("granted", long).await;
    // The answer comes before all of it is sent, and may get lost then.
    assert!(!reply.contains(" 200 "), "{reply}");
    let plain = format!("{get}Host: roost\r\nConnection: close\r\n\r\n");
    let reply = lab.raw("granted", &plain).await;
    assert!(reply.contains(" 200 "), "{reply}");
    for (why, times) in [("without_key", 2), ("malformed", 5), ("too_large", 1)] {
        lab.turned_away(why, times).await;
    }
}

#[tokio::test]
#[ignore = "e2e; shows grant.delete grant.create vm.console operation.list whoami.get on kvm-x86_64; refuses vm.exec vm.create vm.stop on kvm-x86_64"]
async fn a_grant_belongs_to_one_vm_and_ends_at_once() {
    let lab = Lab::start().await;
    let node = &lab.node;
    lab.inside(&format!("roost vm create child {CHILD}")).await;
    let child = agent(node, "child").await;
    let exec = "roost vm exec child --no-stdin -- true";
    lab.inside(exec).await;
    let operations = lab.inside("roost -o json op list").await;
    let operations: List<Operation> = serde_json::from_str(&operations).unwrap();
    let vms = operations.items.iter().map(|operation| operation.vm);
    let vms: BTreeSet<_> = vms.map(|vm| vm.unwrap().to_string()).collect();
    assert_eq!(vms, [child.metadata.id.clone()].into());

    // The child has no grant, because none was passed on.
    let create = format!("roost vm create grandchild {CHILD}");
    lab.is_denied(&child, &create, DenyCode::NoGrant).await;
    let stop = format!("roost vm stop {} --force", lab.granted.metadata.id);
    lab.is_denied(&child, &stop, DenyCode::NotOwned).await;

    let console = "systemd-run --unit held --setenv=PATH --property=StandardOutput=file:/run/held \
                   bash -c 'roost vm console child --replay 65536 < <(sleep 3600)' && timeout 60 \
                   bash -c 'until grep --text --quiet login: /run/held; do sleep 0.3; done'";
    lab.inside(console).await;
    assert_eq!(lab.unit("held").await, "active", "the console stays open");

    ok(node, &["vm", "delete", "sibling", "--force"]).await;
    ok(node, &["grant", "delete", "agents"]).await;
    lab.is_denied(&lab.granted, exec, DenyCode::NoGrant).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !["inactive", "failed"].contains(&lab.unit("held").await.as_str()) {
        assert!(Instant::now() < deadline, "the console outlived the grant");
        sleep(Duration::from_millis(500)).await;
    }
    lab.grant("agents", "granted", USUAL).await;
    // Its name does not give back what was made under the one before, which takes no place either.
    lab.is_denied(&lab.granted, exec, DenyCode::NoGrant).await;
    lab.inside(&format!("roost vm create next {CHILD}")).await;
    agent(node, "next").await;
    let exec = "roost vm exec next --no-stdin -- true";
    lab.inside(exec).await;
    // The copy needs its place, because a stopped VM keeps its CPUs.
    let foreign = &lab.others[1].metadata.id;
    ok(node, &["vm", "delete", foreign, "--project", "other"]).await;
    // A copy is another VM.
    ok(node, &["vm", "stop", "granted"]).await;
    ok(node, &["vm", "clone", "granted", "copy"]).await;
    ok(node, &["vm", "start", "copy"]).await;
    let copy = agent(node, "copy").await;
    lab.is_denied(&copy, exec, DenyCode::NotOwned).await;
    ok(node, &["vm", "delete", "copy", "--force"]).await;
    ok(node, &["vm", "start", "granted"]).await;
    let restarted = agent(node, "granted").await;
    lab.inside(exec).await;
    let me: WhoAmI = serde_json::from_str(&lab.inside("roost -o json whoami").await).unwrap();
    let Principal::Workload(who) = me.principal else {
        panic!("{:?}", me.principal);
    };
    assert_eq!(Some(who.incarnation), restarted.status.incarnation);
    assert_ne!(Some(who.incarnation), lab.granted.status.incarnation);

    ok(node, &["grant", "delete", "agents"]).await;
    lab.grant("short", "granted", &["--expires", "20s"]).await;
    sleep(Duration::from_secs(21)).await;
    lab.is_denied(&lab.granted, &create, DenyCode::NoGrant)
        .await;
    let child = "child".to_owned();
    assert!(
        lab.vms().await.contains(&child),
        "it stays until its time is up"
    );
}

#[tokio::test]
#[ignore = "e2e; shows whoami.get on kvm-x86_64; refuses vm.create vm.delete vm.stop on kvm-x86_64"]
async fn nobody_becomes_another_vm() {
    let lab = Lab::start().await;
    let node = &lab.node;
    let loft = listening("loft").await;
    ok(node, &["fleet", "init", "--user", "alice"]).await;
    let invite: Value = read(node, &["fleet", "invite", "node"]).await;
    let token = invite["token"].as_str().unwrap();
    ok(&loft, &["fleet", "join", token, "--name", "loft"]).await;
    let far: Vm = read(
        node,
        &[&["vm", "create", "far", "--on", "loft"], SMALL].concat(),
    )
    .await;
    ok(node, &["vm", "stop", "far", "--force"]).await;
    let elsewhere = CHILD.replace("attic", "loft");
    let create = format!("roost vm create child {elsewhere}");
    lab.is_denied(&lab.granted, &create, above("nodes")).await;
    lab.inside(&format!("roost vm create child {CHILD}")).await;
    let child = agent(node, "child").await;
    lab.open_raw_socket("child").await;

    let parent = &lab.granted.metadata.id;
    let (status, me) = lab.call("child", "GET", "/v1/whoami", &Value::Null).await;
    let itself = &me["principal"]["workload"]["vm"];
    assert_eq!((status, itself), (200, &json!(child.metadata.id)), "{me}");
    let as_parent = json!({ "workload": { "vm": parent } });
    for header in [
        format!("Roost-Proof: {parent}"),
        format!("Roost-Proof: {as_parent}"),
        format!("Roost-Workload: {parent}"),
        format!("Roost-On-Behalf: {as_parent}"),
        format!("Authorization: Bearer {parent}"),
        "Roost-Manager: nix".to_owned(),
        "X-Forwarded-For: 127.0.0.1".to_owned(),
    ] {
        let rest = format!("Host: roost\r\nConnection: close\r\n{header}\r\n\r\n");
        for request in [
            "GET /v1/whoami".to_owned(),
            format!("DELETE /v1/vms/{parent}"),
            format!("DELETE /v1/vms/{}", far.metadata.id),
        ] {
            let reply = lab
                .raw("child", &format!("{request} HTTP/1.1\r\n{rest}"))
                .await;
            assert!(reply.starts_with("HTTP/1.1 400 "), "{header}: {reply}");
        }
    }
    // As themselves, neither the child nor its parent gets at the VM of another node.
    for (who, vm) in [
        (&child, parent),
        (&child, &far.metadata.id),
        (&lab.granted, &far.metadata.id),
    ] {
        let delete = format!("roost vm delete {vm} --force");
        lab.is_denied(who, &delete, DenyCode::NotOwned).await;
    }
    let left = ["child", "far", "foreign", "granted", "sibling"];
    assert_eq!(lab.vms().await, left);

    // The grant is for the VM that had the name, and its id is never given out again.
    ok(node, &["vm", "delete", "granted", "--force"]).await;
    let spec = json!({ "cpu": { "vcpus": 1 }, "memory": { "mib": 256 }, "protected": false });
    let client = node.client().await.unwrap();
    let create = |id: Option<&str>| {
        let create = json!({ "id": id, "name": "again", "spec": spec });
        let create: CreateVm = serde_json::from_value(create).unwrap();
        client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, create)
    };
    let again = create(Some(parent)).await;
    assert!(
        matches!(&again, Err(ClientError::Api(problem)) if problem.code == ProblemCode::AlreadyExists),
        "{again:?}"
    );
    let created = create(None).await.unwrap();
    let limit = Duration::from_secs(60);
    let done = client.wait(&created.operation, limit).await.unwrap();
    assert_eq!(done.state, OpState::Succeeded, "{done:?}");
    ok(node, &["vm", "delete", "again", "--force"]).await;
    ok(node, &[&["vm", "create", "granted"], SMALL].concat()).await;
    let heir = agent(node, "granted").await;
    // The child of the VM before it still takes the only place of the grant.
    let create = format!("roost vm create second {CHILD}");
    lab.is_denied(&heir, &create, DenyCode::NoGrant).await;
    let stop = format!("roost vm stop {} --force", child.metadata.id);
    lab.is_denied(&heir, &stop, DenyCode::NotOwned).await;
}

#[tokio::test]
#[ignore = "e2e; shows grant.create access.user.set access.acl.list access.acl.set on kvm-x86_64; refuses vm.exec vm.create on kvm-x86_64"]
async fn a_grant_is_worth_what_its_author_may_do() {
    let lab = Lab::start().await;
    let node = &lab.node;
    ok(node, &["grant", "delete", "agents"]).await;
    let bob = node.invite_client("bob", "admin").await.unwrap();
    let grant = [
        "grant",
        "create",
        "bobs",
        "--bind",
        "granted",
        "--max-vms",
        "2",
        "--vm-memory",
        "512M",
        "--vm-disk",
        "6G",
        "--image",
        "guest",
        "--network",
        "user",
    ];
    let granted = bob.roost(&grant).await.unwrap();
    assert!(granted.status.success(), "{granted:?}");
    lab.inside(&format!("roost vm create child {CHILD}")).await;
    agent(node, "child").await;
    let exec = "roost vm exec child --no-stdin -- true";
    lab.inside(exec).await;

    let is_worthless = async || {
        let create = format!("roost vm create second {CHILD}");
        for command in [exec, &create] {
            lab.is_denied(&lab.granted, command, DenyCode::CreatorLost)
                .await;
        }
    };
    ok(node, &["access", "user", "set", "bob", "--disable"]).await;
    is_worthless().await;
    ok(node, &["access", "user", "set", "bob", "--enable"]).await;
    lab.inside(exec).await;

    let entries: List<AclEntry> = read(node, &["access", "acl", "list"]).await;
    let bobs = |acl: &&AclEntry| acl.spec.subject == Subject::User("bob".parse().unwrap());
    for acl in entries.items.iter().filter(bobs) {
        let name = acl.metadata.name.as_str();
        ok(node, &["access", "acl", "set", name, "--role", "viewer"]).await;
    }
    is_worthless().await;
}

#[tokio::test]
#[ignore = "e2e; shows audit.list whoami on kvm-x86_64"]
async fn a_guest_that_floods_harms_only_itself() {
    let lab = Lab::start().await;
    let sibling = &lab.others[0].metadata.id;
    // The shell itself asks for the VM, so it can do that hundreds of times.
    let ask = format!(
        "exec 3<>/dev/tcp/127.0.0.1/1083; \
         printf 'GET /v1/vms/{sibling} HTTP/1.1\\r\\nHost: roost\\r\\nConnection: close\\r\\n\\r\\n' \
         >&3; while read -r -t 5 line <&3; do :; done"
    );
    let forty_seconds = |what: &str| {
        format!("(end=$((SECONDS + 40)); while [ $SECONDS -lt $end ]; do {what}; done) &")
    };
    let (ask, create) = (
        forty_seconds(&ask).repeat(5),
        forty_seconds("roost vm create endless").repeat(3),
    );
    // On a slow machine the others may never be too many. These wait for a body that never comes, so
    // all 20 are there at once, and only 8 may be.
    let wait = "(for n in $(seq 20); do exec {fd}<>/dev/tcp/127.0.0.1/1083; \
                printf 'POST /v1/vms HTTP/1.1\\r\\nHost: roost\\r\\nContent-Length: 9\\r\\n\\r\\n' >&$fd; \
                done; sleep 30) &";
    let flood = format!("(trap '' PIPE; {wait} {ask} {create} wait) >/dev/null 2>&1");
    let (_, ()) = tokio::join!(lab.inside(&flood), async {
        sleep(Duration::from_secs(10)).await;
        // Another guest is served, and so is whoever runs the node.
        let limit = Duration::from_secs(20);
        let whoami = lab.try_inside("sibling", "roost whoami");
        let said = timeout(limit, whoami).await.unwrap();
        assert_eq!(said.code, 0, "{}", said.stderr);
        let stop = ok(&lab.node, &["vm", "stop", "sibling", "--force"]);
        timeout(limit, stop).await.unwrap();
        lab.vms().await;
    });
    lab.turned_away("over_budget", 12).await;
    // Hundreds of equal refusals are a few records that say how many they were.
    let refusals = lab.refusals().await;
    let counts: Vec<_> = refusals.iter().map(|record| record.count).collect();
    assert!(counts.iter().sum::<u32>() > 100, "{counts:?}");
    assert!(counts.len() < 50, "{refusals:?}");
}
