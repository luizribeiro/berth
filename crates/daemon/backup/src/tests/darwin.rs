use std::{
    thread,
    time::{Duration, Instant},
};

use berth_host::UserEffects;
use berth_hostfx::{Bundle, Launchd, UnitKind, UnitManager, prepare_user};

use super::*;

struct Jobs<'a> {
    paths: &'a Paths,
    units: Launchd,
    vms: [VmId; 2],
}

impl Drop for Jobs<'_> {
    fn drop(&mut self) {
        for vm in self.vms {
            for kind in [UnitKind::Backup, UnitKind::Restore] {
                let _ = self.units.stop(&kind.name(self.paths, &vm));
            }
            let until = Instant::now() + Duration::from_secs(5);
            while let Err(error) = self.units.forget(&vm) {
                if Instant::now() >= until {
                    if !thread::panicking() {
                        panic!("archive cleanup failed for {vm}: {error}");
                    }
                    eprintln!("archive cleanup failed for {vm}: {error}");
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts disposable launchd jobs, needs an APFS /tmp and BERTH_BUNDLE with ARM EFI firmware and a sibling berth-archive"]
async fn launchd_restores_encrypted_disks_and_efi_variables_from_apfs() {
    let source = PathBuf::from(std::env::var_os("BERTH_BUNDLE").unwrap());
    let bundle = Bundle::load(&source).unwrap();
    let root = tempfile::tempdir_in("/tmp").unwrap();
    // The daemon starts the key worker beside its executable. A Cargo test has no such sibling.
    let executable = std::env::current_exe().unwrap();
    if !executable.ends_with("test-berthd") {
        let binary = root.path().join("test-berthd");
        let worker = bundle
            .vz()
            .unwrap()
            .vmm_proxy
            .with_file_name("berth-archive");
        fs::copy(executable, &binary).unwrap();
        std::os::unix::fs::symlink(worker, root.path().join("berth-archive")).unwrap();
        let child = std::process::Command::new(binary)
            .args([
                "--ignored",
                "--exact",
                "tests::darwin::launchd_restores_encrypted_disks_and_efi_variables_from_apfs",
            ])
            .output()
            .unwrap();
        let result = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && result.contains("1 passed"),
            "{result}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let node = Node::with_host(
        1,
        |_| {},
        root,
        |paths| {
            prepare_user(&paths).unwrap();
            Arc::new(UserEffects::vz(paths, bundle).unwrap())
        },
    )
    .await;
    let target = VmId::new(UnixMillis(NOW), rand::random());
    let paths = node.host.paths();
    let _jobs = Jobs {
        paths,
        units: Launchd::new(paths.clone()).unwrap(),
        vms: [node.vm, target],
    };
    let pools = [Name::default_storage()];
    let risk = node.choose(None, &pools, false).await.unwrap_err();
    assert!(
        risk.detail.contains("could share physical storage"),
        "{risk:?}"
    );
    assert_eq!(
        node.choose(None, &pools, true).await.unwrap(),
        name("vault")
    );

    let markers: [[u8; 32]; 2] = rand::random();
    let disk = node.volume(node.disks[&name("root")]);
    let vars = node.volume(node.nvram);
    let sources = [(&disk, 8192, markers[0]), (&vars, 4096, markers[1])];
    for (file, offset, marker) in sources {
        file.write_all_at(&marker, offset).unwrap();
    }
    let backup = node.back_up().await;
    let chunks = pieces(&node.vault());
    assert!(!chunks.is_empty());
    for path in chunks {
        assert!(
            !fs::read(path)
                .unwrap()
                .windows(32)
                .any(|bytes| bytes == markers[0] || bytes == markers[1])
        );
    }
    for (file, offset, _) in sources {
        file.write_all_at(&[0; 32], offset).unwrap();
    }

    let opened = node.open(backup).await.unwrap();
    let access = Node::access(&node.owner, &opened);
    let door = access.door.clone();
    let permit = node.permit("backup.restore", backup).await.unwrap();
    node.service.accept_key(&permit, access).await.unwrap();
    let disks = node.fill_vm(backup, door, target).await.unwrap();
    let nvram = node.restored_nvram.lock().unwrap().unwrap();
    for ((source, offset, marker), id) in sources.into_iter().zip([disks[&name("root")], nvram]) {
        let mut found = [0; 32];
        node.volume(id).read_exact_at(&mut found, offset).unwrap();
        assert_eq!(found, marker);
        source.read_exact_at(&mut found, offset).unwrap();
        assert_eq!(found, [0; 32]);
        source.write_all_at(&marker, offset).unwrap();
    }
    node.assert_same(&disks);
}
