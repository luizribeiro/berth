use std::{io, net::TcpListener, os::unix::fs::DirBuilderExt};

use super::client::{run_with_timeout, wait_until};
use super::markers::{Guest, log, marker, refused};
use super::*;
use roost_api::{Image, ImageState, StopReason, Vm};
use roost_types::{Arch, ImageFormat, Sha256};

#[path = "../../../../portable/image-codec/tests/fixtures/debian.rs"]
mod pinned;
use pinned::{QCOW_BYTES, QCOW_SHA, RAW_BYTES, RAW_SHA};

// Cloud-init installs the probe once. Each boot reports the result directly to the attached console.
fn cloud_config(token: &str) -> String {
    format!(
        r#"#cloud-config
write_files:
  - path: /var/lib/cloud/scripts/per-boot/roost-proof
    permissions: '0755'
    content: |
      #!/bin/sh
      modprobe virtio_console 2>/dev/null || true
      exec >/dev/hvc0 2>&1
      set -eu
      trap 'printf "ROOST_DEBIAN_PROOF_FAILED status=%s\n" "$?"' EXIT
      test -d /sys/firmware/efi
      test "$(cloud-id)" = nocloud
      test "$(uname -m)" = aarch64
      test "$(. /etc/os-release; printf '%s:%s' "$ID" "$VERSION_ID")" = debian:13
      test "$(ls /sys/class/net)" = lo
      boot=$(cat /proc/sys/kernel/random/boot_id)
      root=$(findmnt -n -o UUID /)
      test -n "$root"
      disk=$(lsblk -nro PKNAME "$(findmnt -n -o SOURCE /)")
      serial=$(cat "/sys/block/$disk/serial")
      test -n "$serial"
      file=/var/lib/roost-image-proof-{token}
      if test -f "$file"; then
        prior=$(cat "$file")
        test "$prior" = {token}
      else
        prior=fresh
        printf '%s\n' {token} > "$file"
        sync
      fi
      printf 'ROOST_DEBIAN token=%s boot=%s root=%s serial=%s prior=%s\n' {token} "$boot" "$root" "$serial" "$prior"
      trap - EXIT
"#
    )
}

fn slow_cli(lab: &Lab, args: &[&str]) -> String {
    let mut command = lab.command(bin("roost"));
    command.args(["--timeout", "180s"]).args(args);
    ok(run_with_timeout(
        &mut command,
        None,
        Duration::from_secs(195),
    ))
}

fn image_cli(lab: &Lab, args: &[&str]) -> Value {
    serde_json::from_str(&slow_cli(lab, &[&["-o", "json"], args].concat())).unwrap()
}

fn proof_line<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.split_inclusive('\n').find_map(|line| {
        let line = line.strip_suffix('\n')?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        line.split_once(prefix).map(|(_, proof)| proof)
    })
}

#[test]
fn waits_for_a_complete_serial_proof_line() {
    assert_eq!(
        proof_line("noise\nROOST_DEBIAN boot=par", "ROOST_DEBIAN "),
        None
    );
    assert_eq!(
        proof_line("\x1b[0mROOST_DEBIAN boot=full\r\nnext", "ROOST_DEBIAN "),
        Some("boot=full")
    );
}

fn with_debian(backend: &str, pull: bool, boot: fn(&Lab, &str)) {
    let lab = Lab::new(if pull { "image-pull" } else { "image-import" });
    lab.up(backend);
    let daemon = lab.loaded(&lab.state.join("node.plist")).unwrap();
    let import = (!pull).then(|| fixture("debian-arm64.qcow2"));
    let source = if let Some(input) = &import {
        let file = owned_file(input, false);
        assert_eq!(file.metadata().unwrap().len(), QCOW_BYTES);
        input.to_str().unwrap()
    } else {
        pinned::URL
    };
    image_cli(
        &lab,
        &[
            "image",
            if pull { "pull" } else { "import" },
            "debian-proof",
            source,
            "--format",
            "qcow2",
            "--arch",
            "aarch64",
            "--sha256",
            QCOW_SHA,
        ],
    );
    let image: Image = serde_json::from_value(lab.cli(&["image", "show", "debian-proof"])).unwrap();
    assert!(matches!(image.status.state, ImageState::Ready));
    assert_eq!(image.spec.sha256, QCOW_SHA.parse::<Sha256>().unwrap());
    assert_eq!(image.spec.format, ImageFormat::Qcow2);
    assert_eq!(image.spec.arch, Some(Arch::Aarch64));
    assert_eq!(image.status.size, QCOW_BYTES);
    assert_eq!(image.status.virtual_size, RAW_BYTES);

    boot(&lab, backend);
    lab.cli(&["image", "delete", "debian-proof"]);
    lab.down();
    lab.wait_unloaded(&daemon);
}

fn portable(lab: &Lab, backend: &str) {
    let token = marker();
    let config = lab.home.join("image-proof.yaml");
    fs::write(&config, cloud_config(&token)).unwrap();
    let created = image_cli(
        lab,
        &[
            "vm",
            "create",
            "debian-proof",
            "--image",
            "debian-proof",
            "--profile",
            "arm64-linux-v1",
            "--backend",
            backend,
            "--memory",
            "1G",
            "--network",
            "none",
            "--agent",
            "off",
            "--run-strategy",
            "manual",
            "--protected",
            "off",
            "--user-data",
            config.to_str().unwrap(),
        ],
    );
    let guest = Guest::fresh(lab, backend, &created);
    let root = || {
        let mut disks = volume_records(&lab.state, &guest.uid)
            .into_iter()
            .filter_map(|(kind, path)| (kind == "disk").then_some(path));
        let path = disks.next().unwrap();
        assert!(disks.next().is_none());
        path
    };
    let path = root();
    {
        let file = owned_file(&path, false);
        assert_eq!(file.metadata().unwrap().len(), RAW_BYTES);
        assert_eq!(digest(&file), RAW_SHA);
    }

    let mut previous = None;
    let mut prior_boot = None;
    let mut prior_root = None;
    let prefix = format!("ROOST_DEBIAN token={token} boot=");
    for prior in ["fresh", token.as_str()] {
        let started = lab.cli(&["vm", "start", &guest.uid]);
        let vm: Vm = serde_json::from_value(lab.wait_running(&guest.uid, &started, None)).unwrap();
        let incarnation = vm.status.incarnation.unwrap();
        assert_ne!(previous, Some(incarnation));
        previous = Some(incarnation);
        let until = Instant::now() + Duration::from_secs(300);
        let entry = wait_until(until, || {
            let output = log(lab, &guest.uid).filter(|output| output.incarnation == incarnation);
            let entry = output
                .as_ref()
                .and_then(|log| proof_line(&log.text, &prefix))
                .map(str::to_owned);
            if entry.is_none() && Instant::now() >= until {
                let console = output.as_ref().map_or("", |output| output.text.as_str());
                let tail: Vec<_> = console.lines().rev().take(25).collect();
                eprintln!(
                    "{backend} Debian console tail: {}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
            entry
        });
        let (boot, rest) = entry.split_once(" root=").unwrap();
        let (root_id, details) = rest.split_once(" serial=").unwrap();
        let (serial, saved) = details.split_once(" prior=").unwrap();
        assert_eq!(serial, guest.serial);
        assert_eq!(uuid::Uuid::parse_str(boot).unwrap().to_string(), boot);
        assert_eq!(saved, prior);
        if let Some(first) = prior_boot.replace(boot.to_owned()) {
            assert_ne!(first, boot);
        }
        if let Some(first) = prior_root.replace(root_id.to_owned()) {
            assert_eq!(first, root_id);
        }
        guest.stop();
        assert_eq!(root(), path);
    }
    guest.delete(false);
}

#[test]
#[ignore = "e2e, starts roostd without its image worker; shows volume.set volume.show volume.delete on any; refuses image.import image.pull on any"]
fn a_missing_worker_refuses_cli_images_and_allows_a_blank_volume() {
    let lab = Lab::new("missing-worker");
    let alone = lab.home.join("alone");
    fs::DirBuilder::new().mode(0o700).create(&alone).unwrap();
    let roostd = alone.join("roostd");
    fs::copy(bin("roostd").canonicalize().unwrap(), &roostd).unwrap();
    ok(run(
        lab.command(&roostd).args(["user", "up", "--backend", "vz"]),
        None,
    ));
    let daemon = lab.loaded(&lab.state.join("node.plist")).unwrap();
    let local = lab.home.join("blank.raw");
    let raw = [0; 512];
    fs::write(&local, raw).unwrap();
    let sha = Sha256::of(&raw).to_string();
    refused(
        &lab,
        &["image", "import", "refused", local.to_str().unwrap()],
        "image isolation is unavailable",
    );
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let url = format!("https://{}/image.raw", origin.local_addr().unwrap());
    refused(
        &lab,
        &["image", "pull", "refused", &url, "--sha256", &sha],
        "image isolation is unavailable",
    );
    assert_eq!(
        origin.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    lab.cli(&["volume", "set", "blank", "--size", "1G"]);
    let blank: roost_api::Volume =
        serde_json::from_value(lab.cli(&["volume", "show", "blank"])).unwrap();
    assert_eq!(blank.spec.size.0, 1);
    lab.cli(&["volume", "delete", "blank"]);
    lab.down();
    lab.wait_unloaded(&daemon);
}

#[test]
#[ignore = "e2e; shows image.pull image.put image.show storage.import-qcow2 disk.materialize boot.cloud-init boot.uefi abi.disk-serial on vz-arm64"]
fn vz_pulls_and_boots_pinned_debian() {
    with_debian("vz", true, portable);
}

#[test]
#[ignore = "e2e; shows image.import image.show storage.import-qcow2 disk.materialize boot.cloud-init boot.uefi abi.disk-serial on hvf-arm64"]
fn hvf_imports_and_boots_pinned_debian() {
    with_debian("qemu", false, portable);
}

#[test]
#[ignore = "e2e; shows image.import vm.create disk.materialize boot.cloud-init agent.install guest-channel.vsock vm.ssh vm.connect vm.exec vm.stop vm.start on vz-arm64"]
fn vz_first_vm() {
    with_debian("vz", false, |lab, backend| {
        let key = lab.home.join("guest");
        let key = key.to_str().unwrap();
        ok(run(
            lab.command("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f", key]),
            None,
        ));
        let created = image_cli(
            lab,
            &[
                "vm",
                "create",
                "web",
                "--image",
                "debian-proof",
                "--disk",
                "10G",
                "--user",
                "me",
                "--ssh-key",
                &format!("{key}.pub"),
            ],
        );
        let guest = Guest::created(lab, backend, &created);
        let first = lab.wait_running(&guest.uid, &created, None);
        assert!(first["spec"]["placement"]["profile"].is_null());
        assert_eq!(first["status"]["nics"], json!([]));
        let before = first["status"]["incarnation"].as_str().unwrap();
        let token = marker();
        let run = |args: &[&str]| {
            ok(run_with_timeout(
                lab.command(bin("roost")).args(args),
                None,
                Duration::from_secs(315),
            ))
        };
        let user = run(&[
            "vm",
            "ssh",
            "web",
            "--ssh-arg=-F/dev/null",
            "--ssh-arg=-oBatchMode=yes",
            "--ssh-arg=-oIdentitiesOnly=yes",
            &format!("--ssh-arg=-i{key}"),
            &format!("echo {token} > ~/hello && id -un"),
        ]);
        assert_eq!(user, "me\n");
        run(&["vm", "stop", "web"]);
        let stopped = guest.stopped();
        assert_eq!(
            stopped.status.last_stop.unwrap().reason,
            StopReason::Requested
        );
        let started = lab.cli(&["vm", "start", "web"]);
        lab.wait_running(&guest.uid, &started, Some(before));
        let saved = run(&["vm", "exec", "web", "--", "cat", "/home/me/hello"]);
        assert_eq!(saved, format!("{token}\n"));
        guest.stop();
        lab.cli(&["vm", "set", "web", "--protected", "off"]);
        guest.delete(false);
    });
}
