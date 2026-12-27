#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn probe_uses_only_the_bundle_and_requires_a_complete_kernel_pair() {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("helper");
    let file = dir.path().join("bundle.toml");
    let kernel = dir.path().join("Image");
    let mut image = [0; 64];
    image[56..60].copy_from_slice(b"ARMd");
    fs::write(&kernel, image).unwrap();
    fs::write(
        &helper,
        "#!/bin/sh\n[ \"$1\" = probe ] || exit 1\necho '{\"efi\":true,\"directKernel\":true}'\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let probe = |extra: &str| {
        fs::write(
            &file,
            format!("vz={helper:?}\nvmm-proxy={helper:?}\n{extra}"),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_roost-vmm-proxy"))
            .arg("probe-vz")
            .env("ROOST_BUNDLE", &file)
            .output()
            .unwrap()
    };
    let pair = format!("kernel={kernel:?}\ninitrd={kernel:?}");
    for (files, direct) in [("", false), (pair.as_str(), true)] {
        let output = probe(files);
        assert!(output.status.success());
        let facts: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(facts["efi"], true);
        assert_eq!(facts["directKernel"], direct);
    }
    let incomplete = probe(&format!("kernel={kernel:?}"));
    assert!(!incomplete.status.success());
    assert!(String::from_utf8_lossy(&incomplete.stderr).contains("kernel and initrd"));
    fs::write(&helper, "#!/bin/sh\nexit 7\n").unwrap();
    assert!(!probe("").status.success());
}
