//! A guest that creates, uses and deletes a VM on another node, without a secret of its own.
//!
//! fixtures: roost-guest-image
#![allow(clippy::unwrap_used)]

mod common;

use common::{agent, listening, ok, read, unused};
use roost_api::{List, Vm, WhoAmI};
use roost_auth::Principal;
use roost_e2e::{Instance, fixture};
use serde_json::Value;

/// Runs a script as root in the VM `parent`.
async fn inside(node: &Instance, script: &str) -> String {
    common::inside(node, "parent", script).await
}

/// The names of the VMs that run on a node of the fleet.
async fn names_on(home: &Instance, node: &str) -> Vec<String> {
    let list: List<Vm> = read(home, &["vm", "list"]).await;
    let vms = list.items.into_iter();
    vms.filter(|vm| vm.status.node.name.as_str() == node)
        .map(|vm| vm.metadata.name.to_string())
        .collect()
}

#[tokio::test]
#[ignore = "e2e; shows whoami whoami.get grant.create grant.show fleet.join vm.create vm.console vm.exec vm.delete on kvm-x86_64 kvm-arm64"]
async fn a_guest_runs_a_vm_on_another_node() {
    let home = listening("home").await;
    let attic = listening("attic").await;
    ok(&home, &["fleet", "init", "--user", "alice"]).await;
    let invite: Value = read(&home, &["fleet", "invite", "node"]).await;
    let token = invite["token"].as_str().unwrap();
    ok(&attic, &["fleet", "join", token, "--name", "attic"]).await;

    let image = fixture("roost-guest-image").canonicalize().unwrap();
    let image = image.to_str().unwrap();
    ok(
        &home,
        &["image", "import", "guest", image, "--format", "qcow2"],
    )
    .await;
    let small = ["--cpus", "1", "--memory", "1G", "--disk", "6G"];
    let create = ["vm", "create", "parent", "--image", "guest", "--on", "home"];
    ok(&home, &[&create[..], &small].concat()).await;
    let parent = agent(&home, "parent").await;
    // From here on a VM lands somewhere else, unless it names this node.
    ok(&home, &["node", "set", "home", "--explicit-only", "true"]).await;
    let limits = [
        "--max-vms",
        "1",
        "--vm-vcpus",
        "1",
        "--vm-memory",
        "1G",
        "--vm-disk",
        "6G",
        "--max-ttl",
        "10m",
        "--image",
        "guest",
        "--network",
        "user",
        "--any-node",
    ];
    let grant = ["grant", "create", "agents", "--bind", "parent"];
    ok(&home, &[&grant[..], &limits].concat()).await;

    let me: WhoAmI = serde_json::from_str(&inside(&home, "roost -o json whoami").await).unwrap();
    let Principal::Workload(who) = me.principal else {
        panic!("{:?}", me.principal);
    };
    assert_eq!(who.vm.to_string(), parent.metadata.id);
    assert_eq!(Some(who.incarnation), parent.status.incarnation);

    let create = "roost -o json vm create child --somewhere --delete-after 10m \
                  --image guest --cpus 1 --memory 1G --disk 6G";
    let child: Vm = serde_json::from_str(&inside(&home, create).await).unwrap();
    assert_eq!(child.status.node.name.as_str(), "attic");
    assert_eq!(child.metadata.owner.unwrap().chain, [who.vm]);
    assert_eq!(names_on(&home, "attic").await, ["child"]);
    assert_eq!(names_on(&home, "home").await, ["parent"]);

    // The login prompt has no newline. The console also needs its input held open until then.
    let console = r#"
        coproc { exec timeout 180 roost vm console child --replay 65536; }
        reader=$COPROC_PID
        trap 'kill "$reader" 2>/dev/null; wait "$reader" 2>/dev/null' EXIT
        while IFS= read -r -d : chunk; do
            [[ $chunk == *login ]] && exit 0
        done <&"${COPROC[0]}"
        exit 1
    "#;
    inside(&home, console).await;
    agent(&home, "child").await;
    let boot_id = "cat /proc/sys/kernel/random/boot_id";
    let of_child = format!("roost vm exec child --no-stdin -- {boot_id}");
    let of_child = inside(&home, &of_child).await;
    assert_ne!(of_child, inside(&home, boot_id).await);
    assert_eq!(of_child.trim().len(), 36);

    // What the child held is free again, or the only place would stay taken.
    for _ in 0..2 {
        inside(&home, "roost vm delete child --force").await;
        assert_eq!(names_on(&home, "attic").await, Vec::<String>::new());
        unused(&home, "agents").await;
        inside(&home, create).await;
    }
    inside(&home, "roost vm delete child --force").await;

    has_no_secret(&home, token).await;
}

/// Everything that would let somebody act without the VM's own socket.
async fn has_no_secret(home: &Instance, token: &str) {
    // Whatever a key contains, this is a pattern for its longest line.
    let pattern = |secret: &[u8]| -> String {
        let lines = secret.split(|byte| *byte == b'\n');
        let line = lines.max_by_key(|line| line.len()).unwrap();
        assert!(line.len() > 8);
        line.iter().map(|byte| format!("\\x{byte:02x}")).collect()
    };
    let find = |pattern: String| {
        // The guest's own ssh server makes keys for itself, which no node knows.
        format!(
            "LC_ALL=C grep --recursive --files-with-matches --text --perl-regexp --devices=skip \
             --no-messages --exclude-dir=proc --exclude-dir=sys --exclude-dir=store \
             --exclude='ssh_host_*_key' --regexp='{pattern}' / || true"
        )
    };
    let marker = b"\xffa marker\x00\x01";
    let mark = format!("printf '{}' >/var/tmp/marker", pattern(marker));
    inside(home, &mark).await;
    let found = inside(home, &find(pattern(marker))).await;
    assert_eq!(found.trim(), "/var/tmp/marker");

    let mut secrets = vec![b"PRIVATE KEY".to_vec(), token.as_bytes().to_vec()];
    for key in ["node.key", "transport.key"] {
        secrets.push(std::fs::read(home.state_dir().join("daemon").join(key)).unwrap());
    }
    for secret in secrets {
        assert_eq!(inside(home, &find(pattern(&secret))).await, "");
    }
    let files = inside(
        home,
        "find /run/roost-guest /etc/roost /root -type f 2>/dev/null || true",
    )
    .await;
    let known = |file: &&str| !file.starts_with("/run/roost-guest/ssh/");
    assert_eq!(files.lines().find(known), None);
}
