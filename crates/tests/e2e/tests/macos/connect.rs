use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    process::{Child, Stdio},
    sync::mpsc,
    thread,
};

fn guest() -> Lab {
    let mut lab = Lab::new("test");
    let initrd = lab.home.join("initrd");
    let builder =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/macos/fixtures/initrd");
    ok(run(
        lab.command(builder)
            .arg(fixture("busybox"))
            .arg(&initrd)
            .arg(fixture("modules"))
            .arg(fixture("agent")),
        None,
    ));
    let mut bundle = String::new();
    for (name, path) in [
        ("kernel", fixture("kernel")),
        ("initrd", initrd),
        ("vz", bin("roost-vz")),
        ("vmm-proxy", bin("roost-vmm-proxy")),
    ] {
        let path = path.canonicalize().unwrap();
        bundle.push_str(&format!("{name} = {}\n", json!(path)));
    }
    let path = lab.home.join("bundle.toml");
    fs::write(&path, bundle).unwrap();
    lab.env
        .insert("ROOST_BUNDLE".into(), path.to_str().unwrap().into());
    lab
}

struct Forwarder(Child);

impl Drop for Forwarder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn exchange(lab: &Lab) {
    let mut listener = Forwarder(
        lab.command(bin("roost"))
            .args(["-o", "json", "vm", "connect", "arm", "30000"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = listener.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout.take(4096))
            .read_line(&mut line)
            .unwrap();
        let _ = tx.send(line);
    });
    let line = rx
        .recv_timeout(Duration::from_secs(8))
        .expect("TCP listener");
    assert!(line.ends_with('\n'), "incomplete connect response");
    let info: Value = serde_json::from_str(&line).unwrap();
    let listen: SocketAddrV4 = info["listen"].as_str().unwrap().parse().unwrap();
    assert_eq!(*listen.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(listen.port(), 0);
    assert_eq!(info["vm"], "arm");
    assert_eq!(info["port"], 30000);
    let limit = Duration::from_secs(5);
    for _ in 0..3 {
        assert_eq!(listener.0.try_wait().unwrap(), None, "connect exited early");
        let mut client = TcpStream::connect_timeout(&listen.into(), limit).unwrap();
        client.set_read_timeout(Some(limit)).unwrap();
        client.set_write_timeout(Some(limit)).unwrap();
        let mut challenge = [0; 4096];
        rand::fill(&mut challenge);
        client.write_all(&challenge).unwrap();
        let mut reply = [0; 4096];
        client.read_exact(&mut reply).unwrap();
        assert!(reply == challenge, "guest echo mismatch");
    }
    println!("Three TCP sessions via {listen} to guest loopback port 30000");
}

#[tokio::test]
#[ignore = "e2e; shows guest-channel.vsock vm.connect vm.cp vm.exec on vz-arm64; refuses vm.connect on vz-arm64"]
async fn tcp_over_vsock_respects_guest_policy_without_a_nic() {
    let lab = guest();
    lab.up("vz");
    let spec = json!({
        "arch": "aarch64", "memory": {"mib": 512}, "firmware": {"kind": "linux"},
        "disks": {"root": {"source": "blank", "size": 1}}, "nics": {},
        "agent": {"install": "off"}, "runStrategy": "manual",
    });
    let machine = lab.input(
        &["vm", "create", "arm", "-f", "-", "--protected", "off"],
        &spec.to_string(),
    );
    let uid = machine["metadata"]["id"].as_str().unwrap();
    assert_eq!(uuid::Uuid::parse_str(uid).unwrap().to_string(), uid);
    let directory = lab.state.join("vm").join(uid);
    lab.cli(&["vm", "start", "arm"]);
    let runner = lab
        .loaded(&directory.join("runner.plist"))
        .expect("supervised runner");
    let current = wait_for(|| {
        let machine = lab.cli(&["vm", "show", "arm"]);
        assert_eq!(machine["metadata"]["id"], uid);
        (machine["status"]["agent"]["state"] == "ready").then_some(machine)
    });
    let status = &current["status"];
    assert_eq!(status["phase"], "running");
    assert_eq!(status["abi"]["backend"], "vz");
    assert_eq!(status["nics"], json!([]));
    assert_eq!(status["forwards"], json!([]));
    let incarnation = status["incarnation"].as_str().unwrap();
    println!("VZ VM {uid} ready with no NIC or declared forwards");
    {
        let mut console = lab.console("arm");
        console.send(
            "nc -n -ll -p 30000 -e /bin/cat </dev/null & \
             until grep -q ':7530 [0-9A-F]*:0000 0A ' /proc/net/tcp*; do sleep 0.1; done; \
             printf 'ECHO-%s\\n' READY",
            "ECHO-READY",
        );
        exchange(&lab);
        console.send(
            "mkdir -p /etc/roost && printf '[connect]\\nports=[30001]\\n' >/etc/roost/agent.toml \
             && printf 'POLICY-%s\\n' SET",
            "POLICY-SET",
        );
    }
    let denied = run(
        lab.command(bin("roost")).args([
            "--timeout",
            "5s",
            "vm",
            "connect",
            "arm",
            "30000",
            "--stdio",
        ]),
        Some(""),
    );
    let error = String::from_utf8(denied.stderr).unwrap();
    assert_eq!(denied.status.code(), Some(126), "{error}");
    assert!(error.contains("reach port 30000"), "{error}");
    assert!(error.contains("/etc/roost/agent.toml"), "{error}");
    println!("{}", error.trim());
    roost_e2e::check_guest_copy("arm", async |args| {
        Ok(run(lab.command(bin("roost")).args(args), None))
    })
    .await
    .unwrap();
    let after = lab.cli(&["vm", "show", "arm"]);
    assert_eq!(after["metadata"]["id"], uid);
    assert_eq!(after["status"]["incarnation"], incarnation);
    lab.cli(&["vm", "stop", "arm", "--force"]);
    lab.cli(&["vm", "delete", "arm"]);
    lab.wait_unloaded(&runner);
    assert!(!directory.try_exists().unwrap());
}
