use std::{
    thread,
    time::{Duration, Instant},
};

use roost_host::UserEffects;
use roost_hostfx::{Bundle, Launchd, UnitKind, UnitManager, prepare_user};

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
#[ignore = "starts disposable launchd jobs, needs an APFS /tmp and ROOST_BUNDLE with ARM EFI firmware and a sibling roost-archive; shows vm.backup backup.open backup.restore on any; refuses backup.restore on any"]
async fn launchd_restores_encrypted_disks_and_efi_variables_from_apfs() {
    let source = PathBuf::from(std::env::var_os("ROOST_BUNDLE").unwrap());
    let bundle = Bundle::load(&source).unwrap();
    let root = tempfile::tempdir_in("/tmp").unwrap();
    // The daemon starts the key worker beside its executable. A Cargo test has no such sibling.
    let executable = std::env::current_exe().unwrap();
    if !executable.ends_with("test-roostd") {
        let binary = root.path().join("test-roostd");
        let worker = bundle
            .vz()
            .unwrap()
            .vmm_proxy
            .with_file_name("roost-archive");
        fs::copy(executable, &binary).unwrap();
        std::os::unix::fs::symlink(worker, root.path().join("roost-archive")).unwrap();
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
    let mut node = Node::with_host(
        1,
        |_| {},
        root,
        |paths| {
            prepare_user(&paths).unwrap();
            Arc::new(UserEffects::vz(paths, bundle).unwrap())
        },
    )
    .await;
    fs::set_permissions(node.vault(), fs::Permissions::from_mode(0o700)).unwrap();
    node.deps.backends = BackendSelection::new(HostMode::User, vec![Backend::Qemu]).unwrap();
    node.service = crate::new(node.deps.clone());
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
    node.expected_efi = Some(EfiStore::ArmVirt);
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
    assert_eq!(
        node.service
            .checked_mac_efi_bytes(&permit, &access)
            .await
            .unwrap(),
        roost_types::ARM_VIRT_FLASH_BANK_BYTES
    );
    node.service.accept_key(&permit, access).await.unwrap();
    for expected_efi in [None, Some(EfiStore::Vz)] {
        let refused = node
            .service
            .fill(FillVolumes {
                vm: target,
                backup,
                door: door.clone(),
                disks: BTreeMap::new(),
                nvram: VolumeId::new(UnixMillis(NOW), rand::random()),
                expected_efi,
            })
            .await
            .unwrap_err();
        assert!(refused.detail.contains("pinned"), "{refused:?}");
    }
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

#[tokio::test]
async fn mac_checks_both_archive_helpers_before_touching_a_directory() {
    let mut node = Node::new().await;
    fs::remove_dir(node.vault()).unwrap();
    node.deps.backends = BackendSelection::new(HostMode::User, vec![Backend::Vz]).unwrap();
    node.service = crate::new(node.deps.clone());
    let refused = node.take().await.unwrap_err();
    assert!(refused.detail.contains("pinned"), "{refused:?}");
    node.expected_efi = Some(EfiStore::Ovmf);
    let refused = node.take().await.unwrap_err();
    assert!(refused.detail.contains("x86 OVMF"), "{refused:?}");
    let problem = node.choose(None, &[], true).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::NotImplemented);
    assert!(
        problem.detail.contains("both archive helpers"),
        "{problem:?}"
    );
    assert!(!node.vault().exists());
}

#[tokio::test]
async fn mac_backup_roots_cannot_overlap_vm_files_even_through_aliases() {
    use crate::{keeper::Keeper, tree::Tree};
    use std::os::unix::fs::symlink;

    let node = Node::new().await;
    let paths = node.host.paths();
    let root = node.directory.path();
    let vault = node.vault();
    let private =
        |path: &Path| fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    let refuse = |path: &Path| {
        assert!(
            Keeper::on_mac(path, paths, false, true).is_err(),
            "{}",
            path.display()
        );
        assert!(!path.join(roost_backup_core::FORMAT_FILE).exists());
    };
    fs::set_permissions(&vault, fs::Permissions::from_mode(0o750)).unwrap();
    refuse(&vault);
    private(&vault);
    let indirect = root.join("link");
    symlink(&vault, &indirect).unwrap();
    refuse(&indirect);
    refuse(&indirect.join(""));
    private(root);
    refuse(root);
    for directory in [paths.state(), paths.runtime()] {
        let candidate = directory.join("backups");
        fs::create_dir_all(&candidate).unwrap();
        private(&candidate);
        refuse(&candidate);
    }

    let pool = vault.join("external");
    let child = pool.join("candidate");
    fs::create_dir_all(&child).unwrap();
    private(&pool);
    private(&child);
    let link = paths.pool(&PoolId(name("external")));
    symlink(&pool, &link).unwrap();
    refuse(&vault);
    refuse(&pool);
    refuse(&child);
    refuse(&link.join("candidate"));
    fs::remove_file(link).unwrap();

    let tree = Tree::on_mac(&vault, paths).unwrap();
    let held = root.join("held");
    fs::rename(&vault, &held).unwrap();
    symlink(paths.state(), &vault).unwrap();
    tree.write("marker", b"held").unwrap();
    assert_eq!(fs::read(held.join("marker")).unwrap(), b"held");
    assert!(!paths.state().join("marker").exists());
}
