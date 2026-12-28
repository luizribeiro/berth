use super::*;

#[test]
#[ignore = "e2e; shows cpu.nested-off on vz-arm64; shows cpu.nested on vz-arm64 when conditional; refuses cpu.nested on vz-arm64 when conditional"]
fn vz_direct() {
    exercise("vz", None);
}

#[test]
#[ignore = "e2e; shows cpu.nested-off on vz-arm64; shows cpu.nested on vz-arm64 when conditional; refuses cpu.nested on vz-arm64 when conditional"]
fn vz_efi() {
    exercise("vz", Some(&fixture("nested.raw")));
}

#[test]
#[ignore = "e2e; shows cpu.nested-off on hvf-arm64; shows cpu.nested on hvf-arm64 when conditional; refuses cpu.nested on hvf-arm64 when conditional"]
fn qemu_efi() {
    exercise("qemu", Some(&fixture("nested.raw")));
}

fn spec(efi: bool) -> Value {
    let firmware = if efi { "uefi" } else { "linux" };
    json!({
        "arch": "aarch64", "cpu": { "vcpus": 2 }, "memory": { "mib": 512 },
        "disks": { "root": { "source": "blank", "size": 1 } },
        "nics": {}, "agent": { "install": "off" }, "runStrategy": "manual",
        "firmware": { "kind": firmware },
    })
}

fn check_offer(lab: &Lab, backend: &str, supported: bool) {
    let nodes = lab.cli(&["node", "list"]);
    let [node] = nodes["items"].as_array().unwrap().as_slice() else {
        panic!("expected one isolated node: {nodes}");
    };
    let host = &node["status"];
    assert_eq!(host["hostOs"], "macos");
    assert_eq!(host["arch"], "aarch64");
    assert_eq!(host["isolation"], "user");
    assert_eq!(host["path"], "local");
    let [offer] = host["offers"].as_array().unwrap().as_slice() else {
        panic!("expected one backend: {host}");
    };
    assert_eq!(offer["backend"], backend);
    assert_eq!(offer["arch"], "aarch64");
    if backend == "qemu" {
        assert_eq!(offer["accelerator"], "hvf");
    }
    let caps = offer["caps"].as_array().unwrap();
    assert!(caps.contains(&json!("cpu.nested-off")), "{offer}");
    assert_eq!(caps.contains(&json!("cpu.nested")), supported, "{offer}");
}

fn refused(lab: &Lab, backend: &str, flags: &[&str], reason: &str) {
    let create = ["vm", "create", "arm", "--backend", backend, "--nested"];
    let output = lab.output(
        &[&create[..], flags, &["-f", "-"]].concat(),
        Some(&spec(true).to_string()),
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    let response = String::from_utf8_lossy(&output.stdout);
    assert!(
        error.contains(reason) || response.contains(reason),
        "{output:?}"
    );
    assert_eq!(lab.cli(&["vm", "list"])["items"], json!([]));
}

fn exercise(backend: &str, image: Option<&Path>) {
    let supported = match std::env::var_os("ROOST_EXPECT_UNSUPPORTED_NESTING") {
        None => true,
        Some(value) if value == "1" => false,
        Some(_) => panic!("set ROOST_EXPECT_UNSUPPORTED_NESTING=1 or leave it unset"),
    };
    let lab = Lab::new("nested");
    lab.up(backend);
    check_offer(&lab, backend, supported);
    refused(
        &lab,
        backend,
        &["--profile", "arm64-linux-v1", "--dry-run"],
        "nesting off",
    );

    let spec = spec(image.is_some()).to_string();
    let create = ["vm", "create", "arm", "--backend", backend];
    for (nested, flags) in [
        (false, &[][..]),
        (true, &["--nested"][..]),
        (false, &["--nested", "off"][..]),
    ] {
        if nested && !supported {
            refused(&lab, backend, &[], "cpu.nested");
            continue;
        }
        let args = [&create[..], flags, &["--protected", "off", "-f", "-"]].concat();
        let vm = lab.input(&args, &spec);
        let uid = vm["metadata"]["id"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(uid).unwrap().to_string(), uid);
        let status = &vm["status"];
        assert_eq!(vm["spec"]["runStrategy"], "manual");
        assert_eq!(status["phase"], "stopped");
        assert!(status["lock"].is_null() && status["incarnation"].is_null());
        assert!(status["lastStop"].is_null());
        assert_eq!(status["abi"]["backend"], backend);
        assert_eq!(status["nics"], json!([]));
        if let Some(image) = image {
            seed_efi(&lab.state, uid, image, false);
        }
        let first = boot(&lab, uid, backend, image.is_some(), nested, None);
        if nested {
            let second = boot(&lab, uid, backend, image.is_some(), true, Some(&first.run));
            assert_ne!(first.run, second.run);
            assert_eq!(first.identity, second.identity);
            assert_eq!(first.serial, second.serial);
            assert_eq!(first.abi, second.abi);
        }
        lab.cli(&["vm", "delete", uid]);
        assert_eq!(lab.cli(&["vm", "list"])["items"], json!([]));
    }
}

struct Boot {
    run: String,
    identity: Vec<u8>,
    serial: String,
    abi: Value,
}

fn boot(
    lab: &Lab,
    uid: &str,
    backend: &str,
    efi: bool,
    nested: bool,
    previous: Option<&str>,
) -> Boot {
    let start = lab.cli(&["vm", "start", uid]);
    let machine = lab.wait_running(uid, &start, previous);
    let status = &machine["status"];
    assert_eq!(status["abi"]["backend"], backend);
    assert_eq!(status["nics"], json!([]));
    assert_eq!(
        machine["spec"]["cpu"]["nested"].as_bool().unwrap_or(false),
        nested
    );
    let run = status["incarnation"].as_str().unwrap();
    let serial = status["disks"][0]["serial"].as_str().unwrap();
    let ready = format!("ROOST READY arch=aarch64 serial={serial} mac=none ip=none");
    wait_for(|| {
        let result = lab.output(&["vm", "log", uid], None);
        if !result.status.success() {
            return None;
        }
        let log: Value = serde_json::from_slice(&result.stdout).unwrap();
        (log["incarnation"] == run && log["text"].as_str().unwrap().contains(&ready)).then_some(())
    });
    let identity = if backend == "vz" {
        let bytes = read_owned(&lab.state.join("vm").join(uid).join("vz-machine-id"), 4096);
        assert!(!bytes.is_empty());
        bytes
    } else {
        uid.as_bytes().to_vec()
    };
    {
        let mut console = lab.console(uid);
        console.send(
            "test \"$(cat /sys/devices/system/cpu/online)\" = 0-1 && \
             taskset 1 true && taskset 2 true && printf 'SMP-%s\\n' OK",
            "SMP-OK",
        );
        if efi {
            console.send(
                r"test -d /sys/firmware/efi && printf 'EFI-%s\n' OK",
                "EFI-OK",
            );
        }
        if nested {
            pause_and_resume(lab, uid, status, &identity, &mut console);
        } else {
            console.send(r"test ! -e /dev/kvm && printf 'KVM-%s\n' OFF", "KVM-OFF");
        }
    }
    lab.cli(&["vm", "stop", uid, "--grace", "10s"]);
    let stopped = lab.cli(&["vm", "show", uid]);
    assert_eq!(stopped["status"]["phase"], "stopped");
    assert_eq!(stopped["status"]["lastStop"]["reason"], "requested");
    assert_eq!(stopped["status"]["lastStop"]["incarnation"], run);
    println!("{backend} {uid} run {run} serial {serial} SMP-OK nested={nested}");
    Boot {
        run: run.to_owned(),
        serial: serial.to_owned(),
        abi: status["abi"].clone(),
        identity,
    }
}

fn prove_kvm(console: &mut Console, uid: &str, when: &str) {
    for mask in [1, 2] {
        console.send(
            &format!("test -c /dev/kvm && taskset {mask} /kvm-proof"),
            "KVM-PASS arm64 MMIO 42",
        );
    }
    println!("{uid} {when} KVM-PASS arm64 MMIO 42 on both CPUs");
}

fn pause_and_resume(
    lab: &Lab,
    uid: &str,
    original: &Value,
    identity: &[u8],
    console: &mut Console,
) {
    let directory = lab.state.join("vm").join(uid);
    let plist = directory.join("runner.plist");
    let runner = lab.loaded(&plist).expect("missing launchd runner");
    let nonce = rand::random::<u128>();
    console.send(
        &format!(
            "cat /proc/sys/kernel/random/boot_id >/tmp/boot && test \"$(wc -c </tmp/boot)\" -eq 37 && \
             echo {nonce:x} >/tmp/nonce && echo BEFORE-$(cat /tmp/nonce)"
        ),
        &format!("BEFORE-{nonce:x}"),
    );
    prove_kvm(console, uid, "before pause");
    for (action, phase) in [("pause", "paused"), ("resume", "running")] {
        let op = lab.cli(&["vm", action, uid]);
        assert_eq!(op["kind"], action);
        assert_eq!(op["vm"], uid);
        assert_eq!(op["node"], original["node"]["id"]);
        assert_eq!(op["state"], "succeeded", "{op}");
        assert!(op["error"].is_null());
        let machine = lab.cli(&["vm", "show", uid]);
        let status = &machine["status"];
        assert_eq!(machine["metadata"]["id"], uid);
        assert_eq!(machine["spec"]["cpu"]["nested"], true);
        assert_eq!(status["phase"], phase);
        assert_eq!(status["desiredPower"], "running");
        assert_eq!(status["pendingRestart"], json!([]));
        assert!(status["lock"].is_null());
        for key in [
            "incarnation",
            "abi",
            "node",
            "disks",
            "nics",
            "observedGeneration",
        ] {
            assert_eq!(status[key], original[key], "{key} changed after {action}");
        }
        assert_eq!(lab.loaded(&plist).as_ref(), Some(&runner));
        if original["abi"]["backend"] == "vz" {
            assert_eq!(read_owned(&directory.join("vz-machine-id"), 4096), identity);
        }
    }
    console.send(
        "test \"$(cat /tmp/boot)\" = \"$(cat /proc/sys/kernel/random/boot_id)\" && \
         test \"$(cat /sys/devices/system/cpu/online)\" = 0-1 && echo AFTER-$(cat /tmp/nonce)",
        &format!("AFTER-{nonce:x}"),
    );
    prove_kvm(console, uid, "after resume");
}
