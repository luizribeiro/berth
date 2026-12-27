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

#[async_trait]
impl<U: UnitManager + 'static> HostEffects for UserEffects<U> {
    async fn call(&self, request: HostRequest) -> HostResult {
        self.local.call(request).await
    }

    async fn connect_ctl(&self, vm: VmId) -> io::Result<UnixStream> {
        peer::connect_ctl(self.paths(), &vm).await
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
        })
    }
}
