use super::*;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug)]
enum Escalation {
    Force,
    ShortGrace,
}

fn deadline(operation: &Value) -> i64 {
    operation["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "stop")
        .unwrap()["givesUpAt"]
        .as_i64()
        .unwrap()
}

fn start(lab: &Lab, backend: &str) -> (String, String, String) {
    assert_eq!(lab.cli(&["vm", "list"])["items"], json!([]));
    let nodes = lab.cli(&["node", "list"]);
    let offers = nodes["items"][0]["status"]["offers"].as_array().unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0]["backend"], backend);
    if backend == "qemu" {
        assert_eq!(offers[0]["accelerator"], "hvf");
    }
    let spec = json!({
        "arch": "aarch64", "cpu": {"vcpus": 2}, "memory": {"mib": 512},
        "firmware": {"kind": "uefi"}, "runStrategy": "manual",
        "disks": {"root": {"source": "blank", "size": 1}},
        "nics": {}, "agent": {"install": "off"}
    });
    let machine = lab.input(
        &["vm", "create", "power", "--protected", "off", "-f", "-"],
        &spec.to_string(),
    );
    let uid = machine["metadata"]["id"].as_str().unwrap();
    assert_eq!(Uuid::parse_str(uid).unwrap().to_string(), uid);
    let before = lab.cli(&["vm", "show", uid]);
    assert_eq!(before["metadata"]["id"], uid);
    assert_eq!(before["spec"]["nics"], json!({}));
    assert_eq!(before["spec"]["runStrategy"], "manual");
    let status = &before["status"];
    assert_eq!(status["phase"], "stopped");
    assert_eq!(status["abi"]["backend"], backend);
    assert_eq!(status["nics"], json!([]));
    assert!(status["incarnation"].is_null() && status["lastStop"].is_null());
    let serial = status["disks"][0]["serial"].as_str().unwrap();
    seed_efi(&lab.state, uid, &fixture("ignore.raw"), false);
    let reported = lab.cli(&["vm", "start", uid]);
    let running = lab.wait_running(uid, &reported, None);
    let incarnation = running["status"]["incarnation"].as_str().unwrap();
    assert_eq!(running["status"]["nics"], json!([]));
    let prefix = format!("READY aarch64 {serial} ");
    let boot = wait_for(|| {
        let output = lab.output(&["vm", "log", uid], None);
        if !output.status.success() {
            return None;
        }
        let log: Value = serde_json::from_slice(&output.stdout).unwrap();
        if log["incarnation"].is_null() {
            return None;
        }
        assert_eq!(log["incarnation"], incarnation);
        let (_, tail) = log["text"].as_str()?.split_once(&prefix)?;
        Uuid::parse_str(tail.split_whitespace().next()?).ok()
    });
    println!("{backend} VM {uid} run {incarnation} disk {serial} boot {boot}");
    (uid.into(), incarnation.into(), boot.to_string())
}

fn pending_stop(lab: &Lab, uid: &str, incarnation: &str, boot: &str) -> (String, i64) {
    let mut console = lab.console(uid);
    console.send(
        r#"test ! -e /tmp/button && printf "BEFORE-%s\n" "$(cat /tmp/boot)""#,
        &format!("BEFORE-{boot}"),
    );
    let started = Instant::now();
    let first = lab.cli(&["vm", "stop", uid, "--grace", "14s", "--no-wait"]);
    let op = first["id"].as_str().unwrap();
    assert_eq!(first["kind"], "stop");
    assert_eq!(first["vm"], uid);
    assert_eq!(first["state"], "running");
    wait_for(|| {
        let log = lab.cli(&["vm", "log", uid]);
        assert_eq!(log["incarnation"], incarnation);
        assert!(started.elapsed() < Duration::from_secs(5), "{log}");
        let text = log["text"].as_str()?;
        if !text.contains("POWER-IGNORED") {
            return None;
        }
        for line in text.lines() {
            if line.contains("INPUT ") || line.contains("EVENT ") {
                println!("{line}");
            }
        }
        Some(())
    });
    println!("POWER-IGNORED after {:?}", started.elapsed());
    let nonce = rand::random::<u64>();
    console.send(
        &format!(r#"test -e /tmp/button && printf "ALIVE-{nonce}-%s\n" "$(cat /tmp/boot)""#),
        &format!("ALIVE-{nonce}-{boot}"),
    );
    let current = lab.cli(&["vm", "show", uid]);
    assert_eq!(current["metadata"]["id"], uid);
    assert_eq!(current["status"]["lock"]["operation"], op);
    assert_eq!(current["status"]["incarnation"], incarnation);
    let prior = lab.cli(&["op", "show", op]);
    assert_eq!(prior["id"], op);
    assert_eq!(prior["state"], "running");
    let old = deadline(&prior);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    assert!(old > now.as_millis() as i64 + 8000, "{prior}");
    (op.into(), old)
}

fn exercise(backend: &str, escalation: Escalation) {
    let lab = Lab::new("stop");
    lab.up(backend);
    let daemon = lab.loaded(&lab.state.join("node.plist")).unwrap();
    let (uid, incarnation, boot) = start(&lab, backend);
    let dir = lab.state.join("vm").join(&uid);
    let runner = lab.loaded(&dir.join("runner.plist")).unwrap();
    let (op, old) = pending_stop(&lab, &uid, &incarnation, &boot);
    let started = Instant::now();
    let second = match escalation {
        Escalation::Force => lab.cli(&["vm", "stop", &uid, "--force", "--no-wait"]),
        Escalation::ShortGrace => lab.cli(&["vm", "stop", &uid, "--grace", "2s", "--no-wait"]),
    };
    assert_eq!(second["id"], op);
    assert_eq!(second["kind"], "stop");
    assert_eq!(second["vm"], uid);
    let new = deadline(&second);
    assert!(new > 0 && new < old, "{second}");
    let done = wait_for(|| {
        let current = lab.cli(&["op", "show", &op]);
        (current["state"] != "running").then_some(current)
    });
    let elapsed = started.elapsed();
    assert_eq!(done["id"], op);
    assert_eq!(done["vm"], uid);
    assert_eq!(done["state"], "succeeded", "{done}");
    let machine = lab.cli(&["vm", "show", &uid]);
    assert_eq!(machine["metadata"]["id"], uid);
    let status = &machine["status"];
    assert_eq!(status["phase"], "stopped");
    assert!(status["lock"].is_null());
    let stop = &status["lastStop"];
    assert_eq!(stop["incarnation"], incarnation);
    assert_eq!(stop["reason"], "forced");
    let delta = stop["at"].as_i64().unwrap() - new;
    println!(
        "{backend} {escalation:?} {op} deadline {old} -> {new}, elapsed {elapsed:?}, exit {delta}ms"
    );
    match escalation {
        Escalation::Force => assert!(elapsed < Duration::from_secs(4)),
        Escalation::ShortGrace => {
            assert!(delta >= -150, "{stop}");
            assert!((Duration::from_millis(1850)..Duration::from_secs(6)).contains(&elapsed));
        }
    }
    lab.cli(&["vm", "delete", &uid]);
    lab.wait_unloaded(&runner);
    assert!(!dir.try_exists().unwrap());
    assert_eq!(lab.cli(&["vm", "list"])["items"], json!([]));
    lab.down();
    lab.wait_unloaded(&daemon);
}

#[test]
#[ignore = "e2e; shows stop.acpi vm.stop op.show operation.get on vz-arm64"]
fn vz_force() {
    exercise("vz", Escalation::Force);
}

#[test]
#[ignore = "e2e; shows stop.acpi vm.stop op.show operation.get on vz-arm64"]
fn vz_short_grace() {
    exercise("vz", Escalation::ShortGrace);
}

#[test]
#[ignore = "e2e; shows stop.acpi vm.stop op.show operation.get on hvf-arm64"]
fn hvf_force() {
    exercise("qemu", Escalation::Force);
}

#[test]
#[ignore = "e2e; shows stop.acpi vm.stop op.show operation.get on hvf-arm64"]
fn hvf_short_grace() {
    exercise("qemu", Escalation::ShortGrace);
}
