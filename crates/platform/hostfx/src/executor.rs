use std::{collections::BTreeMap, io::ErrorKind, path::PathBuf, sync::Mutex, time::Duration};

use berth_privd_proto::{
    ActiveState, ArchiveJob, ArchiveKind, CoreRequest, HostMode, HostRefusal, HostReply,
    HostRequest, HostResult, MAX_GRACEFUL, PROTO, RefusalKind, RenderedLaunch, UnitState, UnitVerb,
};
use berth_types::{Autostart, Generation, MiB, Millis, VmId};

use crate::{
    Bundle, Env, HostError, Paths, Systemctl, UnitKind, UnitManager,
    accounts::{self, Ownership, me},
    archive, console, facts, files, memory, moving, records,
    render::{drop_ins, loosen, relay_unit, remove_vm_units, vms_slice},
    runtimes,
    shutdown::{self, MAX_SHUTDOWN},
    storage,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Between two looks at a unit that is starting.
const POLL: Duration = Duration::from_millis(200);

/// Carries out requests one at a time. Each may be repeated after a crash at any point.
pub struct Executor<U: UnitManager> {
    paths: Paths,
    bundle: Bundle,
    units: U,
    pub(crate) storage_roots: Vec<PathBuf>,
    pub(crate) ownership: Ownership,
    /// Whoever holds it is the only one who writes to the records of volumes that exist.
    pub(crate) records: Mutex<()>,
}

fn refuse(kind: RefusalKind, message: impl Into<String>) -> HostRefusal {
    HostRefusal::new(kind, message)
}

impl Executor<Systemctl> {
    /// With the real systemd, and the programs that `ROOST_BUNDLE` names.
    pub fn from_env(paths: Paths, env: &dyn Env) -> Result<Self, HostError> {
        let bundle = env
            .var(crate::bundle_variable(env))
            .ok_or_else(|| HostError::Missing("ROOST_BUNDLE is not set".into()))?;
        let bundle = Bundle::load(&PathBuf::from(bundle))?;
        let units = Systemctl {
            user: paths.mode() == HostMode::User,
            bin: bundle.systemctl()?.to_owned(),
        };
        Ok(Self::new(paths, bundle, units))
    }
}

impl<U: UnitManager> Executor<U> {
    pub fn new(paths: Paths, bundle: Bundle, units: U) -> Self {
        Self {
            ownership: Ownership::new(paths.mode()),
            paths,
            bundle,
            units,
            storage_roots: Vec::new(),
            records: Mutex::new(()),
        }
    }

    /// The only directories, besides the state directory, where pools may be.
    #[must_use]
    pub fn with_storage_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.storage_roots = roots;
        self
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    pub fn units(&self) -> &U {
        &self.units
    }

    pub fn handle(&self, request: HostRequest) -> HostResult {
        match request {
            HostRequest::Core(request) => self.core(request),
            HostRequest::Storage(request) => self.storage(request),
        }
    }

    pub(crate) fn hello(&self, proto: u16) -> HostResult {
        if proto != PROTO {
            return Err(refuse(
                RefusalKind::Unsupported,
                format!("berth-privd {VERSION} speaks protocol {PROTO}, and berthd {proto}"),
            ));
        }
        Ok(HostReply::Hello {
            proto: PROTO,
            mode: self.paths.mode(),
            version: VERSION.to_owned(),
        })
    }

    fn core(&self, request: CoreRequest) -> HostResult {
        match request {
            CoreRequest::Hello { proto } => self.hello(proto),
            CoreRequest::Facts => Ok(HostReply::Facts(facts::gather(&self.bundle, &self.units)?)),
            CoreRequest::AllocateUid { vm } => {
                accounts::allocate(&self.paths, &self.ownership, &vm)?
                    .map(HostReply::Uid)
                    .ok_or_else(|| refuse(RefusalKind::NoSpace, "every VM account is taken"))
            }
            CoreRequest::Apply { launch, autostart } => self.apply(&launch, autostart),
            CoreRequest::Unit { vm, verb } => self.unit(&vm, verb),
            CoreRequest::UnitStates => self.unit_states().map(HostReply::Units),
            CoreRequest::ExitRecord { vm } => {
                Ok(HostReply::Exit(records::read_exit(&self.paths, &vm)?))
            }
            CoreRequest::Applied { vm } => {
                let launch = self.usable_launch(&vm)?;
                Ok(HostReply::Applied(launch.map(|launch| launch.generation)))
            }
            CoreRequest::Relay { run } => {
                let unit = relay_unit(&self.paths);
                if run {
                    self.units.start(&unit)?;
                } else {
                    self.units.stop(&unit)?;
                }
                Ok(HostReply::Done)
            }
            CoreRequest::Forget { vm } => self.forget(&vm),
            CoreRequest::SetAutostart { vm, autostart } => {
                accounts::vm_owner(&self.paths, &vm)?;
                self.check_autostart(autostart)?;
                self.set_autostart(&vm, autostart)?;
                Ok(HostReply::Done)
            }
            CoreRequest::SetShutdownLimit { limit } => self.set_shutdown_limit(limit),
            CoreRequest::SetMemoryLimit { limit } => self.set_memory_limit(limit),
            CoreRequest::ConsoleLog { vm, before } => Ok(HostReply::Console(console::log(
                &self.paths,
                &self.ownership,
                &vm,
                before,
            )?)),
            CoreRequest::Archive { vm, job } => self.archive(&vm, &job),
            CoreRequest::BlockMove { vm, operation } => {
                self.block_move(&vm, operation)?;
                Ok(HostReply::Done)
            }
            CoreRequest::RetireMove { vm, operation } => {
                self.retire_move(&vm, operation)?;
                Ok(HostReply::Done)
            }
            CoreRequest::ReleaseMove { vm, operation } => {
                self.release_move(&vm, operation)?;
                Ok(HostReply::Done)
            }
        }
    }

    fn set_shutdown_limit(&self, limit: Millis) -> HostResult {
        if self.paths.mode() == HostMode::User {
            return Err(refuse(
                RefusalKind::Unsupported,
                "the host decides how long the services of a user may take to stop",
            ));
        }
        if limit > MAX_SHUTDOWN {
            let message = "the VMs get at most 25 minutes when the host goes down";
            return Err(refuse(RefusalKind::Invalid, message));
        }
        shutdown::write_limit(&self.paths, limit)?;
        Ok(HostReply::Done)
    }

    fn set_memory_limit(&self, limit: Option<MiB>) -> HostResult {
        if self.paths.mode() == HostMode::User {
            return Err(refuse(
                RefusalKind::Unsupported,
                "the kernel decides what to end when the memory of a user's host runs out",
            ));
        }
        if let Some(limit) = limit {
            if !self.units.has_controller("memory") {
                return Err(refuse(
                    RefusalKind::Unsupported,
                    "the host has no memory controller for the VMs",
                ));
            }
            let used = self.units.memory_in_use(&vms_slice(&self.paths))?;
            if used > limit {
                let message =
                    format!("the VMs use {used} MiB, so a limit of {limit} would end one");
                return Err(refuse(RefusalKind::Busy, message));
            }
        }
        memory::set_limit(&self.paths, limit, || self.units.reload())?;
        if let Some(limit) = limit
            && !self
                .units
                .enforces_memory_limit(&vms_slice(&self.paths), limit)?
        {
            return Err(refuse(
                RefusalKind::Unsupported,
                "the kernel did not apply the memory limit to the VMs",
            ));
        }
        Ok(HostReply::Done)
    }

    fn apply(&self, launch: &RenderedLaunch, autostart: Option<Autostart>) -> HostResult {
        let vm = &launch.vm;
        let bytes = launch.to_bytes().map_err(HostError::from)?;
        accounts::vm_owner(&self.paths, vm)?;
        self.check_autostart(autostart)?;
        self.check_programs(launch)?;
        storage::check_resources(&self.paths, launch)?;

        let generation = runtimes::current_generation(&self.paths, vm)?;
        if launch.generation == generation {
            let current = runtimes::current_launch(&self.paths, vm).ok().flatten();
            if current.as_ref() != Some(launch) {
                return Err(refuse(
                    RefusalKind::Exists,
                    format!("generation {generation} of VM {vm} is another one"),
                ));
            }
        }
        if launch.generation < generation {
            return Err(refuse(
                RefusalKind::Invalid,
                format!(
                    "generation {} of VM {vm} is older than {generation}",
                    launch.generation
                ),
            ));
        }
        if launch.generation != generation {
            let directory = self.paths.generation(vm, launch.generation);
            for directory in [self.paths.generations(vm), directory.clone()] {
                self.ownership.make_dir(&directory, 0o755, me())?;
            }
            files::write_atomic(&directory.join("launch.bin"), &bytes, 0o644)?;
            files::sync_dir(&self.paths.generations(vm))?;
            let target = PathBuf::from("gen").join(launch.generation.to_string());
            files::link_atomic(&target, &self.paths.current(vm))?;
        }
        self.set_autostart(vm, autostart)?;
        self.apply_drop_in(launch)?;
        self.drop_old_generations(vm, launch.generation)?;
        Ok(HostReply::Done)
    }

    fn check_autostart(&self, autostart: Option<Autostart>) -> Result<(), HostRefusal> {
        if autostart.is_some() && self.paths.mode() == HostMode::User {
            return Err(refuse(
                RefusalKind::Unsupported,
                "the units of a user do not survive a reboot, so nothing can start with the host",
            ));
        }
        Ok(())
    }

    /// The runtime must be the current one, or one that an earlier generation pinned.
    fn check_programs(&self, launch: &RenderedLaunch) -> Result<(), HostRefusal> {
        let pinned;
        let bundle = if launch.runtime == self.bundle.id() {
            runtimes::pin(&self.paths, &self.bundle)?;
            &self.bundle
        } else {
            pinned = runtimes::runtime(&self.paths, launch).map_err(|_| {
                refuse(
                    RefusalKind::Invalid,
                    format!("runtime {} is not known here", launch.runtime),
                )
            })?;
            &pinned
        };
        let mut processes = std::iter::once(&launch.vmm).chain(&launch.sidecars);
        match processes.find(|process| bundle.program(process.program).is_none()) {
            None => Ok(()),
            Some(process) => Err(refuse(
                RefusalKind::Unsupported,
                format!("the runtime has no {:?}", process.program),
            )),
        }
    }

    fn set_autostart(&self, vm: &VmId, autostart: Option<Autostart>) -> Result<(), HostError> {
        let path = self.paths.autostart_file(vm);
        match autostart {
            Some(Autostart { order }) => {
                files::write_if_changed(&path, format!("{order}\n").as_bytes(), 0o644).map(|_| ())
            }
            None => files::remove_file(&path).map(|_| ()),
        }
    }

    /// What a host does when it boots, without berthd: each VM starts once the one before it runs or
    /// has failed. Tells of each VM how it went. If the host lost something that a VM needs, its VMM
    /// fails, because the launch file asks for it.
    pub fn autostart(
        &self,
        mut report: impl FnMut(&VmId, Result<(), HostRefusal>),
    ) -> Result<(), HostRefusal> {
        self.restore_drop_ins()?;
        let mut vms = Vec::new();
        for vm in files::entries::<VmId>(&self.paths.vms())? {
            match self.autostart_order(&vm) {
                Ok(order) => vms.extend(order.map(|order| (order, vm))),
                Err(error) => report(&vm, Err(error.into())),
            }
        }
        vms.sort_unstable();
        for (_, vm) in vms {
            let started = self
                .start(&vm)
                .and_then(|unit| Ok(self.wait_until_up(&unit)?));
            report(&vm, started);
        }
        Ok(())
    }

    /// `None` for a VM that does not start with the host, or that somebody stopped.
    fn autostart_order(&self, vm: &VmId) -> Result<Option<u16>, HostError> {
        if self.paths.stopped_file(vm).exists() || moving::pending(&self.paths, vm)?.is_some() {
            return Ok(None);
        }
        let path = self.paths.autostart_file(vm);
        files::read_text(&path)?
            .map(|text| {
                text.trim_end()
                    .parse()
                    .map_err(|_| HostError::Invalid(format!("{} is damaged", path.display())))
            })
            .transpose()
    }

    /// Writes the limits of every VM again. They live in a runtime directory, which a reboot empties.
    fn restore_drop_ins(&self) -> Result<(), HostError> {
        // The VMs start without it rather than not at all, and berthd asks for it again.
        let mut changed = memory::install(&self.paths).unwrap_or(true);
        let vms = files::entries::<VmId>(&self.paths.vms())?;
        for vm in &vms {
            // One damaged VM must not keep every other one down. Its own start will say what is wrong.
            if let Ok(Some(launch)) = runtimes::current_launch(&self.paths, vm) {
                // What failed may have written it all the same.
                changed |= self.write_drop_in(&launch).unwrap_or(true);
            }
        }
        if changed {
            self.units.reload()?;
            for vm in &vms {
                // If this fails, systemd only reads them once more.
                let _ = files::remove_file(&self.unread_file(vm));
            }
        }
        Ok(())
    }

    /// Makes systemd know the limits before it applies them.
    fn apply_drop_in(&self, launch: &RenderedLaunch) -> Result<(), HostError> {
        if self.units.uses_drop_ins() && self.write_drop_in(launch)? {
            self.units.reload()?;
            files::remove_file(&self.unread_file(&launch.vm))?;
        }
        Ok(())
    }

    /// Exists while systemd may not have read the limits, also when a crash came between.
    fn unread_file(&self, vm: &VmId) -> PathBuf {
        self.drop_in_directory(UnitKind::Vmm, vm).join("unread")
    }

    fn drop_in_directory(&self, kind: UnitKind, vm: &VmId) -> PathBuf {
        let unit = kind.name(&self.paths, vm);
        self.paths.units().join(format!("{unit}.d"))
    }

    /// Whether systemd has to read it.
    fn write_drop_in(&self, launch: &RenderedLaunch) -> Result<bool, HostError> {
        let unread = self.unread_file(&launch.vm);
        for (kind, mut text) in drop_ins(launch) {
            let directory = self.drop_in_directory(kind, &launch.vm);
            std::fs::create_dir_all(&directory).map_err(|source| HostError::Io {
                context: format!("creating {}", directory.display()),
                source,
            })?;
            let path = directory.join("berth.conf");
            let current = files::read_text(&path)?;
            if let Some(current) = current.as_ref().filter(|current| **current != text)
                && !self.is_down(&launch.vm)?
            {
                // systemd applies them to what runs already, which may need what it was started with.
                text = loosen(current, &text);
            }
            if current.as_ref() != Some(&text) {
                files::write_atomic(&unread, b"", 0o644)?;
                files::write_atomic(&path, text.as_bytes(), 0o644)?;
            }
        }
        Ok(unread.exists())
    }

    /// Keeps the generation that a running VM was started from, because its proxy still needs it.
    fn drop_old_generations(&self, vm: &VmId, current: Generation) -> Result<(), HostError> {
        let running = records::read_start(&self.paths, vm)?.map(|start| start.generation);
        let mut dropped = false;
        for generation in runtimes::generations(&self.paths, vm)? {
            if generation != current && Some(generation) != running {
                files::remove_tree(&self.paths.generation(vm, generation))?;
                dropped = true;
            }
        }
        if dropped {
            runtimes::unpin_unused(&self.paths)?;
        }
        Ok(())
    }

    /// What a VM could start from. A launch file that is damaged, or that has lost its runtime, is of
    /// no use to anybody.
    fn usable_launch(&self, vm: &VmId) -> Result<Option<RenderedLaunch>, HostError> {
        let launch = runtimes::current_launch(&self.paths, vm).and_then(|launch| {
            if let Some(launch) = &launch {
                runtimes::runtime(&self.paths, launch)?;
            }
            Ok(launch)
        });
        match launch {
            Err(HostError::Invalid(_) | HostError::Missing(_)) => Ok(None),
            Err(HostError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
            launch => launch,
        }
    }

    fn applied(&self, vm: &VmId) -> Result<RenderedLaunch, HostRefusal> {
        runtimes::current_launch(&self.paths, vm)?.ok_or_else(|| records::not_started(vm))
    }

    /// Everything but the start itself. Returns the unit, which has the VM's own limits again.
    fn prepare_start(&self, vm: &VmId) -> Result<String, HostRefusal> {
        self.apply_drop_in(&self.applied(vm)?)?;
        files::remove_file(&self.paths.stopped_file(vm))?;
        records::write_stop_request(&self.paths, vm, None)?;
        Ok(UnitKind::Vmm.name(&self.paths, vm))
    }

    /// Returns the unit once its start is queued.
    fn start(&self, vm: &VmId) -> Result<String, HostRefusal> {
        // Until systemd knows of the start, the VM is down and its volumes may change hands.
        let _lock = moving::lock_for_start(&self.paths, vm)?;
        accounts::check_alone(&self.paths, vm)?;
        self.check_not_archived(vm)?;
        let unit = self.prepare_start(vm)?;
        self.units.start(&unit)?;
        Ok(unit)
    }

    /// Nothing may read or write the disks of a VM that runs.
    fn check_not_archived(&self, vm: &VmId) -> Result<(), HostRefusal> {
        for kind in [UnitKind::Backup, UnitKind::Restore] {
            if !self.is_unit_down(vm, kind)? {
                let message = format!("a backup of VM {vm} is being made or restored");
                return Err(refuse(RefusalKind::Busy, message));
            }
        }
        Ok(())
    }

    fn archive(&self, vm: &VmId, job: &ArchiveJob) -> HostResult {
        let (kind, other) = match job.kind {
            ArchiveKind::Read => (UnitKind::Backup, UnitKind::Restore),
            ArchiveKind::Write => (UnitKind::Restore, UnitKind::Backup),
        };
        // The launcher of a VMM waits for this lock, and then finds what the program holds.
        let _lock = accounts::lock_vm(&self.paths, vm)?;
        accounts::check_alone(&self.paths, vm)?;
        if !self.is_down(vm)? || !self.is_unit_down(vm, other)? {
            return Err(refuse(RefusalKind::Busy, format!("VM {vm} is in use")));
        }
        runtimes::pin(&self.paths, &self.bundle)?;
        archive::write(&self.paths, vm, self.bundle.id(), job)?;
        // One that is left from a berthd that ended has nobody to talk to any more.
        self.units.restart_and_wait(&kind.name(&self.paths, vm))?;
        Ok(HostReply::Done)
    }

    fn wait_until_up(&self, unit: &str) -> Result<(), HostError> {
        loop {
            match self.state_of(unit)? {
                ActiveState::Active => return Ok(()),
                ActiveState::Activating | ActiveState::Deactivating => std::thread::sleep(POLL),
                ActiveState::Inactive | ActiveState::Failed => {
                    return Err(HostError::Program {
                        program: unit.to_owned(),
                        detail: "its journal says why".into(),
                    });
                }
            }
        }
    }

    /// Makes systemd wait for a stop that may take longer than the VM's own.
    fn allow(&self, vm: &VmId, graceful: Millis) -> Result<(), HostError> {
        // Without its launch file a VM can still be stopped, within the limit that it has.
        let Some(mut launch) = runtimes::current_launch(&self.paths, vm).ok().flatten() else {
            return Ok(());
        };
        if graceful > launch.stop.graceful {
            launch.stop.graceful = graceful;
            self.apply_drop_in(&launch)?;
        }
        Ok(())
    }

    fn unit(&self, vm: &VmId, verb: UnitVerb) -> HostResult {
        let unit = UnitKind::Vmm.name(&self.paths, vm);
        // A VM can be stopped whatever happened to its launch file.
        if self.paths.current(vm).read_link().is_err() {
            return Err(records::not_started(vm));
        }
        match verb {
            UnitVerb::Start => drop(self.start(vm)?),
            UnitVerb::Stop { graceful } => {
                if graceful > MAX_GRACEFUL {
                    let message = "a guest gets at most an hour to shut down";
                    return Err(refuse(RefusalKind::Invalid, message));
                }
                files::write_if_changed(&self.paths.stopped_file(vm), b"", 0o644)?;
                self.allow(vm, graceful)?;
                records::write_stop_request(&self.paths, vm, Some(graceful))?;
                self.units.stop(&unit)?;
            }
            UnitVerb::Kill => {
                // systemd must know that the end is wanted before it sees the VMM die.
                records::write_stop_request(&self.paths, vm, Some(Millis(0)))?;
                self.units.stop(&unit)?;
                if !self.is_down(vm)? {
                    let killed = self.units.kill(&unit);
                    // It may have ended just before.
                    if killed.is_err() && !self.is_down(vm)? {
                        killed?;
                    }
                }
            }
            UnitVerb::ResetFailed => self.reset_failed(vm)?,
        }
        Ok(HostReply::Done)
    }

    fn state_of(&self, unit: &str) -> Result<ActiveState, HostError> {
        let states = self.units.states(unit)?;
        Ok(states
            .iter()
            .find(|state| state.name == unit)
            .map_or(ActiveState::Inactive, |state| state.active))
    }

    pub(crate) fn is_down(&self, vm: &VmId) -> Result<bool, HostError> {
        self.is_unit_down(vm, UnitKind::Vmm)
    }

    pub(crate) fn is_unit_down(&self, vm: &VmId, kind: UnitKind) -> Result<bool, HostError> {
        self.state_of(&kind.name(&self.paths, vm))
            .map(ActiveState::is_down)
    }

    fn unit_states(&self) -> Result<Vec<UnitState>, HostRefusal> {
        let pattern = format!("{}-*@*.service", self.paths.unit_prefix());
        let mut vms = BTreeMap::new();
        for raw in self.units.states(&pattern)? {
            let Some((kind, vm)) = UnitKind::parse(&self.paths, &raw.name) else {
                continue;
            };
            if matches!(kind, UnitKind::Backup | UnitKind::Restore) {
                continue;
            }
            let state = vms.entry(vm).or_insert_with(|| UnitState {
                vm,
                vmm: ActiveState::Inactive,
                proxy: ActiveState::Inactive,
                net: ActiveState::Inactive,
                generation: Generation(0),
                incarnation: None,
                damage: None,
            });
            match kind {
                UnitKind::Vmm => state.vmm = raw.active,
                UnitKind::Proxy => state.proxy = raw.active,
                UnitKind::Net => state.net = raw.active,
                UnitKind::Backup | UnitKind::Restore => {}
            }
        }
        for state in vms.values_mut() {
            match records::read_start(&self.paths, &state.vm) {
                Ok(Some(start)) => {
                    state.generation = start.generation;
                    state.incarnation = Some(start.incarnation);
                }
                Ok(None) => {}
                Err(error) => state.damage = Some(error.to_string()),
            }
        }
        Ok(vms.into_values().collect())
    }

    /// Takes back what berthd gave a user's systemd, unless something still runs in it or could be
    /// started. The next berthd gives it again.
    pub fn release_units(&self) -> Result<(), HostError> {
        let has_vms = !files::entries::<VmId>(&self.paths.vms())?.is_empty();
        if has_vms || !self.state_of(&relay_unit(&self.paths))?.is_down() {
            return Ok(());
        }
        remove_vm_units(&self.paths)?;
        self.units.reload()
    }

    fn forget(&self, vm: &VmId) -> HostResult {
        let mut busy = false;
        for kind in UnitKind::ALL {
            let unit = kind.name(&self.paths, vm);
            if !self.state_of(&unit)?.is_down() {
                busy = true;
                // The helpers have no purpose without the VMM, but that one is not ours to stop.
                if kind != UnitKind::Vmm && self.units.uses_drop_ins() {
                    self.units.stop(&unit)?;
                }
            }
        }
        if busy {
            return Err(refuse(
                RefusalKind::Busy,
                format!("units of VM {vm} are still running"),
            ));
        }
        // From here until the account is free, nothing may be given to it.
        let _lock = accounts::lock_vm_if_known(&self.paths, vm)?;
        moving::check(&self.paths, vm)?;
        if let Some(volume) = self.volume_of(vm)? {
            return Err(refuse(
                RefusalKind::Busy,
                format!("volume {volume} still belongs to VM {vm}"),
            ));
        }
        self.reset_failed(vm)?;
        self.units.forget(vm)?;
        let drop_ins = UnitKind::ALL.map(|kind| self.drop_in_directory(kind, vm));
        if self.units.uses_drop_ins() && drop_ins.iter().any(|drop_in| drop_in.exists()) {
            for drop_in in &drop_ins {
                files::remove_tree(drop_in)?;
            }
            self.units.reload()?;
        }
        files::remove_tree(&self.paths.vm_runtime(vm))?;
        files::remove_tree(&self.paths.vm_state(vm))?;
        runtimes::unpin_unused(&self.paths)?;
        Ok(HostReply::Done)
    }

    fn reset_failed(&self, vm: &VmId) -> Result<(), HostError> {
        for kind in UnitKind::ALL {
            let unit = kind.name(&self.paths, vm);
            if self.state_of(&unit)? == ActiveState::Failed {
                self.units.reset_failed(&unit)?;
            }
        }
        Ok(())
    }
}
