use std::io;

use async_trait::async_trait;
use berth_hostfx::{
    Executor, HostError, Paths, Programs, Systemctl, UnitManager, daemon_unit, install_units,
    keep_programs, prepare_user, render_units, storage_roots,
};
use berth_privd_proto::{HostRefusal, HostRequest, HostResult};
use berth_types::VmId;
use tokio::net::UnixStream;

use crate::{HostEffects, local::Local, peer};

/// User mode: runs the executor in this process, as the user.
pub struct UserEffects<U: UnitManager = Systemctl> {
    local: Local<U>,
    #[cfg(target_os = "macos")]
    launchd: bool,
}

impl UserEffects {
    pub fn new(executor: Executor<Systemctl>) -> Result<Self, HostError> {
        // Whoever starts berthd in a terminal does not want systemd to start another.
        let daemon = daemon_unit(executor.paths());
        install(&executor, &Programs::beside_current()?, |unit| {
            unit != daemon
        })?;
        let roots = storage_roots(executor.paths())?;
        Ok(Self {
            local: Local::new(executor.with_storage_roots(roots)),
            #[cfg(target_os = "macos")]
            launchd: false,
        })
    }
}

/// What the VMs of a user need to run without berthd: units, and programs that Nix does not delete.
/// Says whether that changed a unit.
pub(crate) fn install<U: UnitManager>(
    executor: &Executor<U>,
    programs: &Programs,
    wanted: impl Fn(&str) -> bool,
) -> Result<bool, HostError> {
    let (paths, bundle) = (executor.paths(), executor.bundle());
    prepare_user(paths)?;
    keep_programs(paths, bundle, programs.directory())?;
    let mut units = render_units(paths, bundle, programs)?;
    units.retain(|(name, _)| wanted(name));
    let changed = install_units(paths, &units)?;
    if changed {
        executor.units().reload()?;
    }
    Ok(changed)
}

#[cfg(target_os = "macos")]
impl<U: UnitManager + 'static> UserEffects<U> {
    fn has_backup_helpers(&self, daemon: &Programs) -> bool {
        self.supports_portable_archive() && daemon.archive_worker().is_ok()
    }
}

#[async_trait]
impl<U: UnitManager + 'static> HostEffects for UserEffects<U> {
    async fn call(&self, request: HostRequest) -> HostResult {
        self.local.call(request).await
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_ctl(self.paths(), &vm).await
    }

    #[cfg(target_os = "macos")]
    fn supports_portable_archive(&self) -> bool {
        self.launchd
            && self
                .local
                .executor()
                .bundle()
                .vz()
                .and_then(|runtime| runtime.archive_worker())
                .is_ok()
    }

    #[cfg(target_os = "macos")]
    fn supports_mac_backup(&self) -> bool {
        Programs::beside_current().is_ok_and(|daemon| self.has_backup_helpers(&daemon))
    }

    async fn connect_archive(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_archive(self.paths(), &vm).await
    }

    fn paths(&self) -> &Paths {
        self.local.executor().paths()
    }

    async fn release(&self) -> Result<(), HostRefusal> {
        if self.local.executor().units().uses_drop_ins() {
            self.local.release_units().await?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl UserEffects<berth_hostfx::Launchd> {
    pub fn vz(paths: Paths, bundle: berth_hostfx::Bundle) -> Result<Self, HostError> {
        bundle.vz()?.check()?;
        let roots = storage_roots(&paths)?;
        let units = berth_hostfx::Launchd::new(paths.clone())?;
        let executor = Executor::new(paths, bundle, units).with_storage_roots(roots);
        Ok(Self {
            local: Local::new(executor),
            launchd: true,
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn portable_archive_tracks_the_pinned_worker_at_use_time() {
    use berth_hostfx::Bundle;
    use berth_privd_proto::HostMode;
    use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let home = root.path();
    let env = BTreeMap::from([
        (
            "XDG_STATE_HOME".into(),
            home.join("s").display().to_string(),
        ),
        (
            "XDG_RUNTIME_DIR".into(),
            home.join("r").display().to_string(),
        ),
    ]);
    let paths = Paths::new(HostMode::User, None, &env).unwrap();
    prepare_user(&paths).unwrap();
    let proxy = home.join("berth-vmm-proxy");
    let worker = home.join("berth-archive");
    let source = home.join("bundle.toml");
    fs::write(&proxy, "").unwrap();
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        &source,
        format!("vz='/usr/bin/true'\nvmm-proxy='{}'\n", proxy.display()),
    )
    .unwrap();
    let host = UserEffects::vz(paths, Bundle::load(&source).unwrap()).unwrap();
    assert!(!host.supports_portable_archive());
    assert!(!host.supports_mac_backup());
    fs::create_dir(&worker).unwrap();
    assert!(!host.supports_portable_archive());
    fs::remove_dir(&worker).unwrap();
    fs::write(&worker, "").unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!host.supports_portable_archive());
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(host.supports_portable_archive());
    let daemon = Programs::new(home.join("other"));
    assert!(!host.has_backup_helpers(&daemon));
    fs::create_dir(daemon.directory()).unwrap();
    let key_helper = daemon.path("berth-archive");
    fs::copy(&worker, &key_helper).unwrap();
    assert!(host.has_backup_helpers(&daemon));
    fs::set_permissions(&key_helper, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!host.has_backup_helpers(&daemon));
    fs::set_permissions(&key_helper, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&worker).unwrap();
    assert!(!host.supports_portable_archive());
    assert!(!host.supports_mac_backup());
    assert!(!host.has_backup_helpers(&daemon));
    fs::remove_file(key_helper).unwrap();
    assert!(!host.has_backup_helpers(&daemon));
}
