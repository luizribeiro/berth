use super::markers::{Guest, log, marker};
use super::*;
use roost_api::Vm;
use roost_spec::VmPhase;

fn nocloud(backend: &str) {
    let lab = Lab::new("cloud");
    lab.up(backend);
    let daemon = lab.loaded(&lab.state.join("node.plist")).unwrap();
    let data = marker();
    let hostname = format!("nocloud-{}", &data[..8]);
    let spec = json!({
        "arch": "aarch64",
        "memory": {"mib": 1024},
        "firmware": {"kind": "uefi"},
        "disks": {"root": {"source": "blank", "size": 1}},
        "nics": {},
        "agent": {"install": "off"},
        "runStrategy": "manual",
        "cloudInit": {
            "hostname": hostname,
            "userData": format!("#cloud-config\nwrite_files:\n  - path: /var/tmp/roost-check\n    content: '{data}'\n"),
        },
    });
    let created = lab.input(
        &["vm", "create", "ci", "-f", "-", "--protected", "off"],
        &spec.to_string(),
    );
    let guest = Guest::fresh(&lab, backend, &created);
    let uid = guest.uid.as_str();
    let original = guest.stopped();
    seed_efi(&lab.state, uid, &fixture("cloud.raw"), true);
    let stopped = || {
        let vm: Vm = serde_json::from_value(lab.cli(&["vm", "show", uid])).unwrap();
        (vm.status.phase == VmPhase::Stopped && vm.status.lock.is_none()).then_some(vm)
    };
    let plist = guest.directory().join("runner.plist");
    let mut previous = None;
    for prior in ["fresh", &data] {
        lab.cli(&["vm", "start", uid]);
        wait_for(|| plist.try_exists().unwrap().then(|| lab.job(&plist)));
        let output = wait_for(|| {
            let current = log(&lab, uid)?;
            if Some(current.incarnation) == previous {
                return None;
            }
            current
                .text
                .lines()
                .any(|line| {
                    line.strip_prefix("GUEST_END=")
                        .is_some_and(|code| code.parse::<u8>().is_ok())
                })
                .then_some(current)
        });
        previous = Some(output.incarnation);
        for expected in [
            "ALPINE=3.25.1 ARCH=aarch64 NETWORK=lo SEED=roost-seed READONLY=1",
            "/usr/bin/cloud-init 26.2.1",
            &format!("PREVIOUS_DATA={prior}"),
            "detail: DataSourceNoCloud [seed=/dev/vdb]",
            "status: done",
            "errors: []",
            "recoverable_errors: {}",
            &format!("NOCLOUD=nocloud ID={uid} HOSTNAME={hostname} DATA={data}"),
            "GUEST_END=0",
        ] {
            assert!(
                output.text.lines().any(|line| line == expected),
                "missing {expected:?} on {backend}\n{}",
                output.text
            );
        }
        let current = wait_for(stopped);
        assert_vm_identity(&original, &current);
        assert_eq!(current.status.abi, original.status.abi);
        // Poweroff in the fixture leaves desired power set to running.
        lab.cli(&["vm", "stop", uid, "--grace", "5s"]);
        wait_for(stopped);
    }
    guest.delete(false);
    lab.down();
    lab.wait_unloaded(&daemon);
}

#[test]
#[ignore = "e2e; shows boot.cloud-init boot.uefi vm.log on vz-arm64"]
fn vz_efi() {
    nocloud("vz");
}

#[test]
#[ignore = "e2e; shows boot.cloud-init boot.uefi vm.log on hvf-arm64"]
fn hvf_efi() {
    nocloud("qemu");
}
