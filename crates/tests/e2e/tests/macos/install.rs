use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};

use super::markers::{Guest, id, log};
use super::*;

const INIT: &str = r#"#!/bin/sh
set -eu
export PATH=/bin
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
exec </dev/hvc0 >/dev/hvc0 2>&1
trap 'echo INSTALL-FAILED; sleep 1; poweroff -f' EXIT
test "$(uname -m)" = aarch64
test "$(ls /sys/class/net)" = lo
test -b /dev/vda && test ! -b /dev/vdb || exit 1
test "$(cat /sys/block/vda/ro)" = 0
test "$(cat /sys/block/vda/size)" = 2097152
digest=@digest@
size=@size@
payload() { gzip -dc /disk.gz | head -c "$size"; }
hash() { sha256sum | cut -d' ' -f1; }
test "$(payload | hash)" = "$digest"
test "$(hash </dev/vda)" = "$(dd if=/dev/zero bs=1M count=1024 2>/dev/null | hash)"
payload >/dev/vda
sync
test "$(head -c "$size" /dev/vda | hash)" = "$digest"
echo "INSTALL-PASS $(cat /sys/block/vda/serial) $digest"
trap - EXIT
sleep 1
poweroff -f
"#;

pub(super) fn replace_bundle(lab: &mut Lab, key: &str, value: &Path) {
    let original = fs::read_to_string(&lab.env["ROOST_BUNDLE"]).unwrap();
    let mut file = fs::File::create_new(lab.home.join(format!("{key}.toml"))).unwrap();
    let mut changed = 0;
    for line in original.lines() {
        if line
            .split_once('=')
            .is_some_and(|(name, _)| name.trim_end() == key)
        {
            writeln!(file, "{key} = {}", json!(value)).unwrap();
            changed += 1;
        } else {
            writeln!(file, "{line}").unwrap();
        }
    }
    assert_eq!(changed, 1, "expected exactly one bundle entry for {key}");
    lab.env.insert(
        "ROOST_BUNDLE".into(),
        lab.home
            .join(format!("{key}.toml"))
            .to_str()
            .unwrap()
            .into(),
    );
}

fn executable(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn busybox(rd: &Path) {
    // A Nix store BusyBox may be reached through a symlink.
    let source = fs::File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(fixture("busybox"))
        .unwrap();
    assert!(source.metadata().unwrap().is_file());
    let mut bytes = Vec::new();
    source.take((16 << 20) + 1).read_to_end(&mut bytes).unwrap();
    assert!((20..=(16 << 20)).contains(&bytes.len()) && bytes.starts_with(b"\x7fELF\x02\x01"));
    assert_eq!(&bytes[18..20], b"\xb7\x00", "expected static ARM64 BusyBox");
    executable(&rd.join("bin/busybox"), bytes);
    symlink("busybox", rd.join("bin/sh")).unwrap();
}

pub(super) fn prepare(lab: &mut Lab, image: &str) -> String {
    let info = lab.home.symlink_metadata().unwrap();
    assert!(info.is_dir() && info.mode() & 0o077 == 0);
    assert_eq!(info.uid(), rustix::process::getuid().as_raw());
    assert_eq!(
        lab.home.canonicalize().unwrap().parent().unwrap(),
        Path::new("/tmp").canonicalize().unwrap()
    );
    let rd = lab.home.join("installer");
    fs::DirBuilder::new().mode(0o700).create(&rd).unwrap();
    for dir in ["bin", "sys", "dev", "proc"] {
        fs::create_dir(rd.join(dir)).unwrap();
    }

    let pin = read_owned(&fixture(&format!("{image}.sha256")), 65);
    let text = std::str::from_utf8(&pin).unwrap();
    let expected = text.strip_suffix('\n').unwrap_or(text);
    assert_eq!(expected.len(), 64);
    assert!(
        expected
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );

    let size = match image {
        "guest.raw" => 97 << 20,
        "alpine.raw" => 256 << 20,
        _ => panic!("unknown EFI fixture"),
    };
    let source = owned_file(&fixture(image), false);
    assert_eq!(source.metadata().unwrap().len(), size);
    // Verify the staged copy so a changed fixture cannot reach the installer after hashing.
    let path = rd.join("payload");
    assert_eq!(
        std::io::copy(
            &mut source.take(size + 1),
            &mut fs::File::create_new(&path).unwrap()
        )
        .unwrap(),
        size
    );
    let payload = owned_file(&path, false);
    assert_eq!(
        super::disk::check_efi(&payload, image == "alpine.raw"),
        size
    );
    assert_eq!(digest(&payload), expected, "EFI fixture SHA-256 mismatch");
    busybox(&rd);
    executable(
        &rd.join("init"),
        INIT.replace("@digest@", expected)
            .replace("@size@", &size.to_string()),
    );
    ok(run(
        lab.command("/bin/sh")
            .current_dir(&rd)
            .args(["-ec", "set -C; exec /usr/bin/gzip -1 -c <payload >disk.gz"]),
        None,
    ));
    ok(run(
        lab.command("/bin/sh").current_dir(&rd).args([
            "-ec",
            "set -C; exec /usr/bin/cpio -o -H newc >../install.cpio",
        ]),
        Some("bin\nbin/busybox\nbin/sh\nsys\nproc\ndev\ninit\ndisk.gz\n"),
    ));
    replace_bundle(lab, "initrd", &lab.home.join("install.cpio"));
    expected.to_owned()
}

fn disk(guest: &Guest<'_>, volume: Option<&str>, direct: bool) {
    let vm = guest.lab.cli(&["vm", "show", &guest.uid]);
    let spec = &vm["spec"];
    assert_eq!(
        spec["firmware"]["kind"],
        if direct { "linux" } else { "uefi" }
    );
    if !direct {
        assert_eq!(spec["placement"]["profile"], "arm64-linux-v1");
    }
    let source = &spec["disks"]["root"]["source"];
    if let Some(id) = volume {
        assert_eq!(source, &json!({"volume":"bootdisk"}));
        assert_eq!(vm["status"]["disks"][0]["volume"], id);
    } else {
        assert_eq!(source, "blank");
        assert!(vm["status"]["disks"][0]["volume"].is_null());
    }
}

pub(super) fn install<'a>(
    lab: &'a Lab,
    backend: &'a str,
    expected: &str,
    attached: impl FnOnce(&Guest<'_>),
) -> Guest<'a> {
    assert!(lab.loaded(&lab.state.join("node.plist")).is_some());
    let nodes = lab.cli(&["node", "list"]);
    assert_eq!(nodes["items"].as_array().unwrap().len(), 1);
    let status = &nodes["items"][0]["status"];
    assert_eq!(status["isolation"], "user");
    assert_eq!(status["path"], "local");
    assert_eq!(status["offers"][0]["backend"], backend);
    for resource in ["vm", "volume"] {
        assert_eq!(lab.cli(&[resource, "list"])["items"], json!([]));
    }
    lab.cli(&["volume", "set", "bootdisk", "--size", "1G"]);
    let volume = lab.cli(&["volume", "show", "bootdisk"]);
    let vid = id(&volume);
    assert_eq!(volume["spec"]["size"], 1);
    assert!(volume["status"]["attachedTo"].is_null());
    assert_eq!(volume["status"]["allocated"], 0);
    let spec = json!({"memory":{"mib":1024},"disks":{"root":{"source":{"volume":"bootdisk"}}},"nics":{},"agent":{"install":"off"},"runStrategy":"manual"});
    let mut direct = spec.clone();
    direct["arch"] = json!("aarch64");
    direct["firmware"] = json!({"kind":"linux"});
    let create = |name: &str, flag: &str, value: &str, config: &Value| {
        lab.input(
            &[
                "vm",
                "create",
                name,
                flag,
                value,
                "-f",
                "-",
                "--protected",
                "off",
            ],
            &config.to_string(),
        )
    };
    let installer = Guest::fresh(lab, "vz", &create("installer", "--backend", "vz", &direct));
    disk(&installer, Some(vid), true);
    let uid = &installer.uid;
    lab.cli(&["vm", "start", uid]);
    let pass = format!("INSTALL-PASS {} {expected}", installer.serial);
    wait_for(|| {
        let output = log(lab, uid)?;
        assert!(
            !output.text.lines().any(|line| line == "INSTALL-FAILED"),
            "installer refused the guest disk"
        );
        output.text.lines().any(|line| line == pass).then_some(())
    });
    wait_for(|| (lab.cli(&["vm", "show", uid])["status"]["phase"] == "stopped").then_some(()));
    lab.cli(&["vm", "stop", uid]);
    lab.cli(&["vm", "delete", uid]);

    let source = Guest::fresh(
        lab,
        backend,
        &create("portable", "--profile", "arm64-linux-v1", &spec),
    );
    assert_ne!(source.uid, installer.uid);
    disk(&source, Some(vid), false);
    attached(&source);
    let clone = Guest::fresh(lab, backend, &lab.cli(&["vm", "clone", &source.uid, "arm"]));
    assert_ne!(clone.uid, installer.uid);
    assert_ne!(clone.uid, source.uid);
    assert_ne!(clone.serial, source.serial);
    disk(&clone, None, false);
    lab.cli(&["vm", "delete", &source.uid]);
    lab.cli(&["volume", "delete", "bootdisk"]);
    assert_eq!(lab.cli(&["volume", "list"])["items"], json!([]));
    let remaining = lab.cli(&["vm", "list"]);
    assert_eq!(remaining["items"].as_array().unwrap().len(), 1);
    assert_eq!(id(&remaining["items"][0]), clone.uid);
    clone
}

fn alpine(first: &str, other: &str) {
    let mut lab = Lab::new("install");
    let expected = prepare(&mut lab, "alpine.raw");
    lab.up(&format!("{first},{other}"));
    let guest = install(&lab, first, &expected, |_| {});
    let mut marker = alpine_boot(&lab, &guest.uid, first, &guest.serial, "fresh");
    for backend in [other, first] {
        lab.cli(&[
            "vm",
            "switch-backend",
            &guest.uid,
            "--to",
            backend,
            "--reset-efi",
        ]);
        let vm = lab.cli(&["vm", "show", &guest.uid]);
        assert_eq!(vm["status"]["abi"]["backend"], backend);
        assert_eq!(vm["status"]["disks"][0]["serial"], guest.serial);
        marker = alpine_boot(&lab, &guest.uid, backend, &guest.serial, &marker);
    }
    guest.delete(false);
    assert_eq!(lab.cli(&["vm", "list"])["items"], json!([]));
}

#[test]
#[ignore = "e2e; shows volume.set volume.show volume.delete vm.clone abi.disk-serial boot.uefi on vz-arm64; shows vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn guest_vz_installed_alpine_round_trip() {
    alpine("vz", "qemu");
}

#[test]
#[ignore = "e2e; shows volume.set volume.show volume.delete vm.clone abi.disk-serial boot.uefi on hvf-arm64; shows vm.switch-backend on vz-arm64>hvf-arm64 hvf-arm64>vz-arm64"]
fn guest_hvf_installed_alpine_round_trip() {
    alpine("qemu", "vz");
}
