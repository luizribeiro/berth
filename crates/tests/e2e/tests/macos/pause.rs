use super::markers::{marker, refused};
use super::*;

const SMP: &str = r#"test "$(cat /sys/devices/system/cpu/online)" = 0-1"#;
const SAME_BOOT: &str = r#"test "$(cat /tmp/boot)" = "$(cat /proc/sys/kernel/random/boot_id)""#;
const READ_DISK: &str = "dd if=/dev/vda bs=1M skip=133 count=1 2>/dev/null | head -n 2 >/tmp/prior";
const WRITE_DISK: &str = "dd of=/dev/vda bs=1M seek=133 conv=notrunc && sync";

fn queued_input(lab: &Lab, uid: &str, nonce: &str, resume: impl FnOnce()) {
    let command = format!(
        "{SAME_BOOT} && {READ_DISK} && \
         test \"$(head -1 /tmp/prior)\" = \"$(cat /tmp/boot)\" && \
         test \"$(tail -1 /tmp/prior)\" = \"$(cat /tmp/nonce)\" && \
         echo QUEUED-$(cat /tmp/nonce)"
    );
    lab.replay(uid, 4096).queued_input(nonce, &command, resume);
}

fn guest_reboot(lab: &Lab, uid: &str, nonce: &str) {
    let boots = || {
        lab.cli(&["vm", "log", uid])["text"]
            .as_str()
            .unwrap()
            .matches("ROOST READY")
            .count()
    };
    let before = boots();
    {
        let mut console = lab.console(uid);
        console.send(
            &format!(
                "cat /proc/sys/kernel/random/boot_id >/tmp/boot && echo {nonce} >>/tmp/boot && \
                 cat /tmp/boot | {WRITE_DISK} && echo SYNCED-$(tail -1 /tmp/boot)"
            ),
            &format!("SYNCED-{nonce}"),
        );
        console.send(
            r"test -c /dev/hvc0 && printf 'GUEST-%s\n' REBOOT && /bin/busybox reboot -f",
            "GUEST-REBOOT",
        );
    }
    wait_for(|| (boots() > before).then_some(()));
    lab.console(uid).send(
        &format!(
            "{SMP} && test ! -e /tmp/boot && {READ_DISK} && \
             test \"$(head -1 /tmp/prior | wc -c)\" -eq 37 && \
             test \"$(wc -c </proc/sys/kernel/random/boot_id)\" -eq 37 && \
             test \"$(head -1 /tmp/prior)\" != \"$(cat /proc/sys/kernel/random/boot_id)\" && \
             echo REBOOTED-$(tail -1 /tmp/prior)"
        ),
        &format!("REBOOTED-{nonce}"),
    );
}

fn paused_refusals(lab: &Lab, uid: &str) {
    refused(
        lab,
        &["vm", "stop", uid, "--grace", "10s"],
        "cannot shut down gracefully",
    );
    refused(
        lab,
        &["vm", "snapshot", "create", uid, "saved"],
        "stop the VM before changing its snapshots",
    );
    refused(
        lab,
        &["vm", "backup", uid],
        "stop the VM before a macOS backup",
    );
    for args in [
        &["vm", "exec", uid, "--no-stdin", "--", "true"][..],
        &["vm", "connect", uid, "30000", "--stdio"],
    ] {
        refused(lab, args, "a user paused this VM");
    }
}

fn exercise(backend: &str, efi: bool, legacy: bool) {
    let mut lab = Lab::new("test");
    if legacy {
        let bundle = fixture("old.toml").canonicalize().unwrap();
        lab.env
            .insert("ROOST_BUNDLE".into(), bundle.to_str().unwrap().to_owned());
    }
    let up = || {
        lab.up(backend);
        lab.loaded(&lab.state.join("node.plist")).unwrap()
    };
    let daemon = up();
    let uid = node::create(&lab, backend, efi, json!({"cpu":{"vcpus":2}, "nics":{}}));
    let uid = uid.as_str();
    let directory = lab.state.join("vm").join(uid);
    let plist = directory.join("runner.plist");
    for action in ["pause", "resume"] {
        refused(&lab, &["vm", action, uid], "the VM is stopped");
    }
    let original = node::start(&lab, uid, None);
    let first = original["incarnation"].as_str().unwrap();
    assert_eq!(original["abi"]["backend"], backend);
    let runner = lab.loaded(&plist).unwrap();
    assert!(node::ready(&lab, uid, &original).is_none());
    let machine_id = || read_owned(&directory.join("vz-machine-id"), 4096);
    let identity = (backend == "vz").then(machine_id);
    let verify = |phase: &str, incarnation: &str| {
        let machine = lab.cli(&["vm", "show", uid]);
        assert_eq!(machine["metadata"]["id"], uid);
        let status = &machine["status"];
        for key in ["abi", "node", "disks"] {
            assert_eq!(status[key], original[key]);
        }
        assert_eq!(status["incarnation"], incarnation);
        assert_eq!(status["desiredPower"], "running");
        assert_eq!(status["pendingRestart"], json!([]));
        assert_eq!(status["nics"], json!([]));
        if let Some(bytes) = &identity {
            assert_eq!(&machine_id(), bytes);
        }
        assert_eq!(lab.loaded(&plist).as_ref(), Some(&runner));
        if status["phase"] != phase || !status["lock"].is_null() {
            return false;
        }
        let mut paused = status["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["kind"] == "paused");
        if phase == "paused" {
            let condition = paused.next().unwrap();
            assert_eq!(condition["ok"], false);
            assert!(
                condition["message"]
                    .as_str()
                    .unwrap()
                    .contains("roost vm resume")
            );
        }
        assert!(paused.next().is_none());
        true
    };
    wait_for(|| verify("running", first).then_some(()));
    let nonce = marker();
    lab.console(uid).send(
        &format!(
            "{SMP} && cat /proc/sys/kernel/random/boot_id >/tmp/boot && \
             test \"$(wc -c </tmp/boot)\" -eq 37 && echo {nonce} >/tmp/nonce && \
             cat /tmp/boot /tmp/nonce | {WRITE_DISK} && echo BEFORE-$(cat /tmp/nonce)"
        ),
        &format!("BEFORE-{nonce}"),
    );
    if legacy {
        let mut console = lab.console(uid);
        for action in ["pause", "resume"] {
            refused(
                &lab,
                &["vm", action, uid],
                "this VM runs an older proxy, stop and start it with this release",
            );
            assert!(verify("running", first));
            console.send(
                &format!("{SAME_BOOT} && echo {action}-$(cat /tmp/nonce)"),
                &format!("{action}-{nonce}"),
            );
        }
        drop(console);
        lab.cli(&["vm", "stop", uid, "--grace", "10s"]);
    } else {
        let transition = |action: &str, phase: &str, incarnation: &str| {
            let op = lab.cli(&["vm", action, uid]);
            assert_eq!(op["kind"], action);
            assert_eq!(op["vm"], uid);
            assert_eq!(op["node"], original["node"]["id"]);
            assert_eq!(op["state"], "succeeded");
            assert!(op["error"].is_null());
            assert!(verify(phase, incarnation), "stale status after {action}");
        };
        refused(&lab, &["vm", "resume", uid], "already running");
        transition("pause", "paused", first);
        transition("pause", "paused", first);
        paused_refusals(&lab, uid);
        assert!(verify("paused", first));
        lab.down();
        lab.wait_unloaded(&daemon);
        assert_eq!(lab.loaded(&plist).as_ref(), Some(&runner));
        assert_eq!(up(), daemon);
        wait_for(|| verify("paused", first).then_some(()));
        queued_input(&lab, uid, &nonce, || transition("resume", "running", first));
        refused(&lab, &["vm", "resume", uid], "already running");
        assert!(verify("running", first));
        lab.console(uid).send(
            &format!("{SMP} && {SAME_BOOT} && echo RESUMED-$(cat /tmp/nonce)"),
            &format!("RESUMED-{nonce}"),
        );
        let restarted = node::start(&lab, uid, Some(first));
        let second = restarted["incarnation"].as_str().unwrap();
        lifecycle::restarted((first, &original["abi"]), (second, &restarted["abi"])).unwrap();
        assert!(node::ready(&lab, uid, &restarted).is_none());
        wait_for(|| verify("running", second).then_some(()));
        lab.console(uid).send(
            &format!(r"{SMP} && test ! -e /tmp/nonce && printf 'NEW-%s\n' BOOT"),
            "NEW-BOOT",
        );
        guest_reboot(&lab, uid, &nonce);
        assert!(verify("running", second), "guest reboot replaced the VMM");
        transition("pause", "paused", second);
        lab.cli(&["vm", "stop", uid, "--force"]);
    }
    let stopped = lab.cli(&["vm", "show", uid]);
    assert_eq!(stopped["status"]["phase"], "stopped");
    assert_eq!(stopped["status"]["desiredPower"], "stopped");
    assert!(stopped["status"]["lock"].is_null());
    refused(&lab, &["vm", "resume", uid], "the VM is stopped");
    lab.cli(&["vm", "delete", uid]);
    lab.wait_unloaded(&runner);
    assert!(!directory.try_exists().unwrap());
    lab.down();
    lab.wait_unloaded(&daemon);
}

#[test]
#[ignore = "e2e; shows lifecycle.pause lifecycle.readopt console.serial boot.direct-kernel vm.pause vm.resume vm.restart on vz-arm64; refuses vm.pause vm.resume vm.stop vm.snapshot.create vm.backup vm.exec vm.connect on vz-arm64"]
fn vz_direct() {
    exercise("vz", false, false);
}

#[test]
#[ignore = "e2e; shows lifecycle.pause lifecycle.readopt console.serial boot.uefi vm.pause vm.resume vm.restart on vz-arm64; refuses vm.pause vm.resume vm.stop vm.snapshot.create vm.backup vm.exec vm.connect on vz-arm64"]
fn vz_efi() {
    exercise("vz", true, false);
}

#[test]
#[ignore = "e2e; shows lifecycle.pause lifecycle.readopt console.serial boot.uefi vm.pause vm.resume vm.restart on hvf-arm64; refuses vm.pause vm.resume vm.stop vm.snapshot.create vm.backup vm.exec vm.connect on hvf-arm64"]
fn hvf_efi() {
    exercise("qemu", true, false);
}

#[test]
#[ignore = "e2e; refuses vm.pause vm.resume on vz-arm64 when old-proxy"]
fn old_proxy_vz_direct() {
    exercise("vz", false, true);
}

#[test]
#[ignore = "e2e; refuses vm.pause vm.resume on vz-arm64 when old-proxy"]
fn old_proxy_vz_efi() {
    exercise("vz", true, true);
}

#[test]
#[ignore = "e2e; refuses vm.pause vm.resume on hvf-arm64 when old-proxy"]
fn old_proxy_hvf_efi() {
    exercise("qemu", true, true);
}
