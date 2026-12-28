use super::markers::{id, marker, refused};
use super::*;
use std::{
    io::{ErrorKind, Read},
    net::{Ipv4Addr, SocketAddr, TcpStream},
};

pub(super) fn create(lab: &Lab, backend: &str, efi: bool, mut spec: Value) -> String {
    spec["arch"] = json!("aarch64");
    spec["firmware"] = json!({"kind": if efi { "uefi" } else { "linux" }});
    spec["memory"] = json!({"mib": 512});
    spec["disks"] = json!({"root": {"source": "blank", "size": 1}});
    spec["agent"] = json!({"install": "off"});
    spec["runStrategy"] = json!("manual");
    let made = lab.input(
        &["vm", "create", "arm", "-f", "-", "--protected", "off"],
        &spec.to_string(),
    );
    let uid = id(&made);
    let guest = lab.cli(&["vm", "show", "arm"]);
    assert_eq!(guest["metadata"]["id"], uid);
    assert_eq!(guest["spec"]["runStrategy"], "manual");
    let status = &guest["status"];
    assert_eq!(status["phase"], "stopped");
    assert!(status["incarnation"].is_null() && status["lastStop"].is_null());
    assert_eq!(status["abi"]["backend"], backend);
    if efi {
        seed_efi(&lab.state, uid, &fixture("guest.raw"), false);
    }
    uid.to_owned()
}

pub(super) fn start(lab: &Lab, uid: &str, previous: Option<&str>) -> Value {
    let reported = match previous {
        Some(_) => lab.cli(&["vm", "restart", uid, "--grace", "10s"]),
        None => lab.cli(&["vm", "start", uid]),
    };
    lab.wait_running(uid, &reported, previous)["status"].take()
}

fn online(lab: &Lab) {
    wait_for(|| {
        run(
            lab.command(bin("roost"))
                .args(["--timeout", "2s", "node", "list"]),
            None,
        )
        .status
        .success()
        .then_some(())
    });
}

pub(super) fn ready(lab: &Lab, uid: &str, status: &Value) -> Option<Ipv4Addr> {
    let serial = status["disks"][0]["serial"].as_str().unwrap();
    let mac = match status["nics"].as_array().unwrap().as_slice() {
        [] => "none",
        [nic] => nic["mac"].as_str().unwrap(),
        nics => panic!("unexpected NICs: {nics:?}"),
    };
    let marker = format!("ROOST READY arch=aarch64 serial={serial} mac={mac} ip=");
    let address = wait_for(|| {
        let out = lab.output(&["vm", "log", uid], None);
        if !out.status.success() {
            let message = String::from_utf8_lossy(&out.stderr);
            assert!(
                message.contains("shown nothing on its console"),
                "{message}"
            );
            return None;
        }
        let log: Value = serde_json::from_slice(&out.stdout).unwrap();
        if log["incarnation"] != status["incarnation"] {
            return None;
        }
        let (_, tail) = log["text"].as_str().unwrap().split_once(&marker)?;
        let (ip, _) = tail.split_once('\n')?;
        Some(ip.trim().to_owned())
    });
    if mac == "none" {
        assert_eq!(address, "none");
        None
    } else {
        let ip: Ipv4Addr = address.parse().unwrap();
        assert!(ip.is_private(), "expected VZ NAT address, got {ip}");
        Some(ip)
    }
}

fn tcp(console: &mut Console, ip: Ipv4Addr) {
    let port = rand::random_range(49152..=u16::MAX);
    let nonce = marker();
    console.send(
        &format!("echo LISTEN; echo {nonce} | nc -n -l -w 8 -p {port}"),
        "LISTEN",
    );
    let address = SocketAddr::from((ip, port));
    let mut stream =
        wait_for(
            || match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
                Ok(stream) => Some(stream),
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => None,
                Err(error) => panic!("guest TCP at {address}: {error}"),
            },
        );
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut received = [0; 33];
    stream.read_exact(&mut received).unwrap();
    assert_eq!(received.as_slice(), format!("{nonce}\n").as_bytes());
}

#[test]
#[ignore = "e2e; refuses roostd.user.up roostd.user.down on any"]
fn crossed_instances_cannot_start_or_stop_each_others_daemon() {
    let first = Lab::new("test");
    let second = Lab::new("test");
    first.up("");
    online(&first);
    let collide = |state: &Lab, runtime: &Lab| {
        for args in [&["user", "up"][..], &["user", "down", "--stop-vms"]] {
            let out = run(
                state
                    .command(bin("roostd"))
                    .env("XDG_RUNTIME_DIR", &runtime.env["XDG_RUNTIME_DIR"])
                    .args(args),
                None,
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && error.contains("another daemon owns"),
                "{error}"
            );
        }
    };
    collide(&second, &first);
    assert!(!second.state.join("node.plist").try_exists().unwrap());
    second.up("");
    online(&second);
    collide(&first, &second);
    for lab in [&first, &second] {
        lab.cli(&["node", "list"]);
    }
}

fn lifecycle(order: &str, backend: &str, efi: bool) {
    let lab = Lab::new("test");
    lab.up(order);
    online(&lab);
    let daemon = ok(run(
        lab.command(bin("roostd")).args(["user", "status"]),
        None,
    ));
    assert!(daemon.contains("running"), "{daemon}");
    let vz = backend == "vz";
    let mut spec = if vz {
        json!({"nics":{"lan":{"reach":"all"}}})
    } else {
        json!({"nics":{}})
    };
    if !vz && order == "vz,qemu" {
        spec["placement"] = json!({"require":{"backend":"qemu"}});
    }
    let uid = create(&lab, backend, efi, spec);
    let uid = uid.as_str();
    let directory = lab.state.join("vm").join(uid);
    let show = || lab.cli(&["vm", "show", "arm"]);
    let original = start(&lab, uid, None);
    assert_eq!(original["abi"]["backend"], backend);
    let ip = ready(&lab, uid, &original);
    assert_eq!(ip.is_some(), vz);
    let machine_id = || read_owned(&directory.join("vz-machine-id"), 4096);
    let identity = vz.then(machine_id);
    if let Some(bytes) = &identity {
        assert!(!bytes.is_empty());
        let sample = lab.home.join("sample.raw");
        fs::write(&sample, [0; 4096]).unwrap();
        refused(
            &lab,
            &[
                "image",
                "import",
                "test",
                sample.to_str().unwrap(),
                "--arch",
                "aarch64",
            ],
            "image inspection on macOS",
        );
        refused(
            &lab,
            &["vm", "backup", uid, "--stop"],
            "stop the VM before a macOS backup",
        );
        assert_eq!(show()["status"]["incarnation"], original["incarnation"]);
    }

    const MOUNT: &str = "mount -t efivarfs efivarfs /sys/firmware/efi/efivars";
    const VARIABLE: &str = "/sys/firmware/efi/efivars/Roost-910a1156-49d4-42e7-b02b-75229bc19b13";
    let data = marker();
    let variable = marker();
    // The EFI system partition occupies the first 97 MiB.
    let offset = if efi { 128 } else { 0 };
    {
        let mut console = lab.console(uid);
        if efi {
            let set = format!(r"printf '\007\000\000\000{variable}' >{VARIABLE}");
            console.send(&format!("{MOUNT} && {set} && echo SET"), "SET");
        }
        let write = format!("dd of=/dev/vda bs=1M seek={offset} conv=notrunc");
        console.send(
            &format!("echo {data} | {write} && sync && echo SAVED"),
            "SAVED",
        );
        if let Some(ip) = ip {
            tcp(&mut console, ip);
        }
    }
    let runner = lab.job(&directory.join("runner.plist"));
    lab.kill_node();
    online(&lab);
    let verify = |status: &Value| {
        let run = &status["incarnation"];
        assert!(run.is_string());
        assert_eq!(ready(&lab, uid, status).is_some(), vz);
        let current = show();
        assert_eq!(current["metadata"]["id"], uid);
        let observed = &current["status"];
        assert_eq!(observed["incarnation"], *run);
        assert_eq!(observed["phase"], "running");
        assert_eq!(observed["abi"], original["abi"]);
        assert_eq!(
            observed["disks"][0]["serial"],
            original["disks"][0]["serial"]
        );
        assert_eq!(observed["nics"][0]["mac"], original["nics"][0]["mac"]);
        if let Some(bytes) = &identity {
            assert_eq!(&machine_id(), bytes);
        }
        let mut console = lab.console(uid);
        if efi {
            let read = format!("dd if={VARIABLE} bs=1 skip=4 2>/dev/null");
            console.send(
                &format!("test -e {VARIABLE} || {MOUNT}; {read}; echo"),
                &variable,
            );
        }
        console.send(
            &format!("dd if=/dev/vda bs=1M skip={offset} count=1 2>/dev/null | head -c 32; echo"),
            &data,
        );
    };
    let adopted = lab.wait_running(uid, &show(), None);
    assert_eq!(adopted["status"]["incarnation"], original["incarnation"]);
    verify(&adopted["status"]);
    lab.cli(&["vm", "stop", uid, "--grace", "10s"]);
    let stopped = show();
    assert_eq!(stopped["status"]["phase"], "stopped");
    assert_eq!(stopped["status"]["lastStop"]["reason"], "requested");
    if vz {
        let log = lab.cli(&["vm", "log", uid]);
        assert!(log["text"].as_str().unwrap().contains("ROOST POWER BUTTON"));
    }
    let verify_restart = |previous: &Value, next: &Value| {
        lifecycle::restarted(
            (&previous["incarnation"], &previous["abi"]),
            (&next["incarnation"], &next["abi"]),
        )
        .unwrap();
        verify(next);
    };
    let second = start(&lab, uid, None);
    verify_restart(&original, &second);
    let third = start(&lab, uid, Some(second["incarnation"].as_str().unwrap()));
    assert_ne!(third["incarnation"], original["incarnation"]);
    verify_restart(&second, &third);
    if vz {
        refused(&lab, &["vm", "reset", uid], "reset");
    }
    ok(run(
        lab.command(bin("roostd"))
            .args(["user", "down", "--stop-vms"]),
        None,
    ));
    lab.up(order);
    online(&lab);
    assert_eq!(show()["status"]["phase"], "stopped");
    verify_restart(&third, &start(&lab, uid, None));
    lab.cli(&["vm", "stop", uid, "--force"]);
    assert_eq!(show()["status"]["phase"], "stopped");
    lab.cli(&["vm", "delete", uid]);
    assert!(!directory.try_exists().unwrap());
    lab.wait_unloaded(&runner);
}

#[test]
#[ignore = "e2e; shows boot.direct-kernel abi.disk-serial lifecycle.readopt console.serial vm.stop vm.restart roostd.user.status roostd.user.down abi.mac stop.acpi on vz-arm64; refuses lifecycle.reset vm.reset vm.backup image.import on vz-arm64"]
fn vz_direct() {
    lifecycle("", "vz", false);
}

#[test]
#[ignore = "e2e; shows boot.uefi nvram.persistent abi.disk-serial lifecycle.readopt console.serial vm.stop vm.restart roostd.user.status roostd.user.down abi.mac stop.acpi on vz-arm64; refuses lifecycle.reset vm.reset vm.backup image.import on vz-arm64"]
fn vz_efi() {
    lifecycle("vz", "vz", true);
}

#[test]
#[ignore = "e2e; shows boot.uefi nvram.persistent abi.disk-serial lifecycle.readopt console.serial vm.stop vm.restart roostd.user.status roostd.user.down on hvf-arm64"]
fn hvf_efi() {
    lifecycle("qemu", "qemu", true);
}

#[test]
#[ignore = "e2e; shows boot.uefi nvram.persistent abi.disk-serial lifecycle.readopt console.serial vm.stop vm.restart roostd.user.status roostd.user.down vm.create on hvf-arm64"]
fn mixed_vz_first() {
    lifecycle("vz,qemu", "qemu", true);
}

#[test]
#[ignore = "e2e; shows boot.uefi nvram.persistent abi.disk-serial lifecycle.readopt console.serial vm.stop vm.restart roostd.user.status roostd.user.down abi.mac stop.acpi vm.create on vz-arm64; refuses lifecycle.reset vm.reset vm.backup image.import on vz-arm64"]
fn mixed_hvf_first() {
    lifecycle("qemu,vz", "vz", true);
}
