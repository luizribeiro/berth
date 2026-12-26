//! Backups of the VMs here, and VMs that come out of backups.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use berth_api::{
    Backup, BackupAccess, BackupOrigin, BackupVm, Operation, Problem, ProblemCode, RestoreBackup,
    StopReason, VmCreated,
};
use berth_auth::{OwnerChain, Permit, Privilege};
use berth_backup_core::{BackedUpVm, stamp};
use berth_ops::{Define, Errand, OwnVolume, Pause, VmOp};
use berth_service::{
    About, DiskToTake, FillVolumes, KeptVolume, TakeBackup, WantedBackup,
    projects::{hear_of_project, project_named},
    settings,
};
use berth_spec::{Asker, DiskSource, GuestIdentity, mint, mint_copy};
use berth_store::{Expect, StoreError};
use berth_types::{BackupId, Blake3, GiB, HowTaken, Millis, Name, VmId};

use crate::{
    Node,
    admission::{IdState, NewVm, STALE_ID},
    asked_by,
    definition::graceful,
    internal,
    operations::{Change, locked},
    reconfigure::New,
    records::{Before, DiskRow, Inherited, Made, OperationRow, VmRow},
    vms::check_start,
};

/// How often to look at most when a VM changes each time before its backup begins.
const ATTEMPTS: u32 = 5;

fn conflict(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

fn needed(bytes: u64) -> GiB {
    GiB(bytes.div_ceil(1 << 30))
}

/// How sure one can be of what the disks have, by how the last run ended.
pub fn how_left(row: &VmRow) -> HowTaken {
    if let Some(inherited) = row.inherited.filter(|got| got.after == row.last_run) {
        return inherited.how;
    }
    match row.last_stop.as_ref().map(|stop| stop.reason) {
        // No guest has ever written to them.
        None if row.last_run.is_none() => HowTaken::Stopped,
        Some(StopReason::Guest | StopReason::Requested | StopReason::Expired) => HowTaken::Stopped,
        Some(
            StopReason::Forced
            | StopReason::GuestPanic
            | StopReason::OutOfMemory
            | StopReason::Crashed
            | StopReason::HostShutdown,
        ) => HowTaken::PowerCut,
        None | Some(StopReason::LaunchFailed | StopReason::Unknown) => HowTaken::Unknown,
    }
}

/// Its disks may not be what the record says, or nobody has made them yet.
fn check_settled(row: &VmRow, then: &str) -> Result<(), Problem> {
    if row.definition.applied {
        return Ok(());
    }
    let detail = format!("a change of the VM waits for its next start; start it once, then {then}");
    Err(conflict(detail))
}

fn backed_up(row: &VmRow) -> BackedUpVm {
    let mut spec = row.spec().clone().into_inner();
    if row.definition.seed.is_some() {
        // The guest looks for its disk again, and a VM with nothing but old disks gets one only if its
        // spec says so.
        spec.cloud_init.get_or_insert_default();
    }
    BackedUpVm {
        name: row.name.clone(),
        project: row.project.name.clone(),
        labels: row.labels.clone(),
        spec,
        origins: row.definition.origins.clone(),
        has: row.definition.has.clone(),
        identity: row.definition.identity.clone().into(),
        unknown: BTreeSet::new(),
    }
}

/// The disks that an operation gives a VM in the place of others.
fn is_new(define: &Define, disk: &DiskRow) -> bool {
    define.volumes.iter().any(|own| own.id == disk.volume)
}

impl Node {
    pub async fn back_up(
        self: &Arc<Self>,
        permit: &Permit,
        wanted: BackupVm,
    ) -> Result<Operation, Problem> {
        permit.require("vm.backup")?;
        for _ in 1..ATTEMPTS {
            match self.try_back_up(permit, &wanted).await {
                Err(problem) if problem.code == ProblemCode::PreconditionFailed => {}
                result => return result,
            }
        }
        self.try_back_up(permit, &wanted).await
    }

    /// Fails if the VM changes after this has looked at it.
    async fn try_back_up(
        self: &Arc<Self>,
        permit: &Permit,
        wanted: &BackupVm,
    ) -> Result<Operation, Problem> {
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        let row = &stored.record;
        if let Some(lock) = &row.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        check_settled(row, "back it up")?;
        let unit = self.unit(vm).await?;
        let chosen = wanted.graceful_seconds;
        let chosen = chosen.map(|seconds| Millis(u64::from(seconds) * 1_000));
        let pause = chosen.unwrap_or_else(|| graceful(row.spec()));
        if let Some(unit) = &unit {
            if !wanted.stop {
                let detail = "the VM runs, and only one that is down can be backed up so far";
                let hint = "--stop shuts it down for as long as its disks are read, and starts it \
                            again";
                return Err(conflict(detail).with_hint(hint));
            }
            permit.require_also(Privilege::VmPower)?;
            check_start(row, self.deps.clock.now())?;
            self.check_restart(row)?;
            self.check_graceful(unit, pause)?;
        }
        let mut pools = vec![Name::default_storage()];
        pools.extend(row.spec().disks.values().map(|disk| disk.storage.clone()));
        let backups = self.deps.late.backups()?;
        let sizes = row.definition.disks.values().filter_map(|disk| disk.size);
        let root = backups.choose_root(WantedBackup {
            root: wanted.root.as_ref(),
            vm,
            project: &row.project,
            pools: &pools,
            size: sizes.fold(GiB(0), GiB::saturating_add),
            same_disk: wanted.same_disk,
        });
        let root = root.await?;
        let on_host = self.launch_on_host(vm).await?;
        let backup = BackupId::new(self.deps.clock.now(), rand::random());
        let node = self.clone();
        let begun = self.begin(vm, Some(stored.version), move |row| {
            let (pause, before) = if unit.is_some() {
                node.hold_all(row)?;
                let next = node.refreshed(row, false, on_host)?;
                let (define, before) = row.start_with(next, true);
                let graceful = pause;
                (Some(Pause { graceful, define }), before)
            } else {
                (None, None)
            };
            let op = VmOp::Backup {
                vm,
                backup,
                root,
                pause,
            };
            Ok(Change {
                before,
                ..Change::from(op)
            })
        });
        Ok(begun.await?.operation)
    }

    /// What another service does for an operation. `row` is the operation as it was when this
    /// process began to drive it.
    pub async fn errand(&self, row: &OperationRow, errand: Errand) -> Result<(), Problem> {
        let backups = self.deps.late.backups()?;
        match (&row.op, errand) {
            // They were done before a restart. The program has forgotten the key since.
            (VmOp::Backup { .. }, Errand::Take) if row.is_done(VmOp::READ) => Ok(()),
            (VmOp::Restore { .. }, Errand::Fill) if row.is_done(VmOp::WRITE) => Ok(()),
            (
                VmOp::Backup {
                    vm, backup, root, ..
                },
                errand,
            ) => match errand {
                Errand::Take => {
                    let taken = self.to_take(*vm, *backup, root).await?;
                    backups.take(taken).await
                }
                Errand::Check => backups.finish(root, *vm, *backup).await,
                Errand::GiveUp => {
                    backups.give_up(root, *vm, *backup).await;
                    Ok(())
                }
                Errand::Fill | Errand::Keep => Err(internal("a backup restores nothing")),
            },
            (
                VmOp::Restore {
                    vm,
                    backup,
                    door,
                    define,
                    ..
                },
                errand,
            ) => match errand {
                Errand::Fill => {
                    let definition = self.row(*vm).await?.record.definition;
                    let disks = definition.disks.iter();
                    let new = disks.filter(|(_, disk)| is_new(define, disk));
                    let volumes = FillVolumes {
                        backup: *backup,
                        door: door.clone(),
                        vm: *vm,
                        disks: new
                            .map(|(name, disk)| (name.clone(), disk.volume))
                            .collect(),
                        nvram: definition.nvram,
                    };
                    backups.fill(volumes).await
                }
                Errand::Keep => self.keep_replaced(row).await,
                _ => Err(internal("a restore stores nothing")),
            },
            _ => Err(internal("the operation needs no backups")),
        }
    }

    async fn to_take(&self, vm: VmId, id: BackupId, root: &Name) -> Result<TakeBackup, Problem> {
        let row = self.row(vm).await?.record;
        let mut disks = BTreeMap::new();
        for (name, disk) in &row.definition.disks {
            let size = disk.size;
            let size = size.ok_or_else(|| internal(format!("the disk {name} has no size")))?;
            let taken = DiskToTake {
                volume: disk.volume,
                size,
                image: disk.base.map(|base| base.digest),
            };
            disks.insert(name.clone(), taken);
        }
        Ok(TakeBackup {
            id,
            root: root.clone(),
            vm,
            project: row.project.clone(),
            how: how_left(&row),
            definition: backed_up(&row),
            disks,
            nvram: row.definition.nvram,
        })
    }

    /// Gives the disks that a restore has replaced to the project, before the VM lets go of them.
    async fn keep_replaced(&self, operation: &OperationRow) -> Result<(), Problem> {
        let Some(before) = &operation.before else {
            return Err(internal("nobody knows what the VM was before"));
        };
        let vm = operation.op.vm();
        let row = self.row(vm).await?.record;
        let used = &row.definition.disks;
        let disks = before
            .definition
            .disks
            .iter()
            .zip(before.definition.spec.disks.values());
        for ((name, disk), spec) in disks {
            if used
                .get(name)
                .is_some_and(|used| used.volume == disk.volume)
            {
                continue;
            }
            let at = stamp(operation.operation.created_at);
            let (day, time) = (&at[..8], &at[9..13]);
            let own_name = format!("{}-{name}-before-{day}-{time}", row.name);
            let volume = KeptVolume {
                name: own_name.parse().unwrap_or_else(|_| name.clone()),
                ..row.kept_volume(name, disk, &spec.storage)?
            };
            self.let_go_of(vm, volume).await?;
        }
        Ok(())
    }

    /// From now on the volume is not one that goes with the VM.
    async fn let_go_of(&self, vm: VmId, volume: KeptVolume) -> Result<(), Problem> {
        let storage = self.deps.late.storage()?;
        let write = self.deps.store.write(move |tx| {
            tx.use_reserve();
            let stored = tx.get::<VmRow>(&vm.to_string())?.ok_or(StoreError::Stale)?;
            let mut row = stored.record;
            row.unused.retain(|own| own.id != volume.id);
            let kept = OwnVolume {
                id: volume.id,
                keep: true,
            };
            if !row.drop.contains(&kept) {
                row.drop.push(kept);
            }
            storage.keep_volume(tx, volume)?;
            tx.put(&row, Expect::Version(stored.version))
        });
        write.await?;
        Ok(())
    }

    /// Gives a VM that is down the disks of a backup. Everything else of it stays.
    pub async fn restore_over(
        self: &Arc<Self>,
        permit: &Permit,
        opens: &Permit,
        access: BackupAccess,
    ) -> Result<Operation, Problem> {
        permit.require("vm.restore")?;
        opens.require("backup.open")?;
        permit.require_also(Privilege::VmConfigure)?;
        permit.require_also(Privilege::VmCredentials)?;
        let vm = permit.vm_id()?;
        let backups = self.deps.late.backups()?;
        let backup = backups.check_access(opens, &access).await?;
        let beside = "restore it as another VM with --as";
        if backup.vm != vm {
            return Err(conflict("this is a backup of another VM").with_hint(beside));
        }
        let stored = self.row(vm).await?;
        let row = &stored.record;
        if let Some(lock) = &row.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        if self.unit(vm).await?.is_some() {
            return Err(conflict("the VM runs; stop it first"));
        }
        check_settled(row, "restore it")?;
        let mut next = self.refreshed(&mut row.clone(), false, None)?;
        let next = next.get_or_insert_with(|| row.definition.clone());
        if let Some(name) = next
            .disks
            .keys()
            .find(|name| !backup.disks.contains_key(*name))
        {
            let detail = format!("the VM has a disk {name} that is missing from the backup");
            return Err(conflict(detail).with_hint(beside));
        }
        let mut room = BTreeMap::<Name, GiB>::new();
        for (name, bytes) in &backup.disks {
            let Some(disk) = next.disks.get_mut(name) else {
                let detail = format!("the VM has no disk {name} any more, and the backup has one");
                return Err(conflict(detail).with_hint(beside));
            };
            if disk.made == Made::Attached {
                let detail = format!(
                    "the disk {name} is a volume that does not belong to the VM alone, so nothing \
                     else takes its place"
                );
                return Err(conflict(detail).with_hint(beside));
            }
            let size = disk.size.unwrap_or(GiB(0));
            if size < needed(*bytes) {
                let detail = format!(
                    "the disk {name} was larger when the backup was made: {}, and now it is {size} \
                     GiB",
                    needed(*bytes)
                );
                return Err(conflict(detail).with_hint(beside));
            }
            let pool = row.spec().disks.get(name).map(|disk| disk.storage.clone());
            let wanted = room.entry(pool.unwrap_or_else(Name::default_storage));
            let wanted = wanted.or_insert(GiB(0));
            *wanted = wanted.saturating_add(size);
            *disk = DiskRow {
                volume: self.new_volume(),
                made: Made::ForTheVm,
                size: Some(size),
                base: None,
            };
        }
        if let Err(refusal) = self.check_pools(room).await? {
            return Err(Problem::new(ProblemCode::NoCapacity, refusal.reason));
        }
        next.nvram = self.new_volume();
        next.nvram_from = None;
        next.identity = next.identity.clone().back_in_time(&mut rand::rng());
        next.abi = Some(self.check_hardware(vm, &row.name, next, next.abi.as_ref())?);
        let next = next.clone();
        let node = self.clone();
        let door = access.door.clone();
        let sent_to = door.clone();
        backups.accept_key(opens, access).await?;
        let begun = self.begin(vm, Some(stored.version), move |row| {
            let before = Before::of(row);
            row.replace_disks(next);
            row.inherited = Some(Inherited {
                how: backup.how,
                after: row.last_run,
            });
            node.hold_more(&mut node.state().ledger, row, None)?;
            let replaced = before.definition.disks.values();
            let replaced = replaced.filter(|disk| row.unused.contains(&disk.own()));
            let replaced = replaced.map(|disk| OwnVolume {
                id: disk.volume,
                keep: true,
            });
            let define = Define {
                undo: true,
                drop: replaced.chain(row.to_drop()).collect(),
                ..row.definition.since(Some(&before.definition))
            };
            let op = VmOp::Restore {
                vm,
                backup: backup.id,
                door,
                define,
                exists: true,
            };
            Ok(Change {
                before: Some(before),
                ..Change::from(op)
            })
        });
        let begun = begun.await;
        if begun.is_err() {
            backups.forget_key(&sent_to);
        }
        Ok(begun?.operation)
    }

    /// Makes a VM with the disks of a backup. Nobody starts it but whoever asks for that: its guest
    /// may still do what the original does.
    pub async fn restore_beside(
        self: &Arc<Self>,
        permit: &Permit,
        new: RestoreBackup,
    ) -> Result<VmCreated, Problem> {
        permit.require("backup.restore")?;
        permit.require_also(Privilege::VmConfigure)?;
        permit.require_also(Privilege::VmCredentials)?;
        let RestoreBackup {
            id,
            name,
            project,
            labels,
            spec,
            identity,
            same_identity,
            access,
        } = new;
        let vm = id.ok_or_else(|| internal("a restore reached the node without an id"))?;
        let principal = permit
            .principal()
            .ok_or_else(|| internal("nobody asks for this VM"))?;
        let creator = principal
            .creator(self.deps.late.fleet()?.roster().policy())
            .ok_or_else(|| {
                let detail = "nobody would answer for the VM: a guest cannot restore a backup";
                Problem::new(ProblemCode::Forbidden, detail)
            })?;
        let asked_by = asked_by(principal)?;
        let body = (
            permit.backup_id()?,
            vm,
            &name,
            &project,
            &access.door,
            &labels,
            &spec,
            &identity,
        );
        let body = serde_json::to_vec(&body).map_err(|error| internal(error.to_string()))?;
        let body = Blake3::of(&body);
        match self.id_state(vm).await? {
            IdState::Known(row) if (&row.asked_by, row.body) == (&asked_by, body) => {
                return self.created(vm).await;
            }
            IdState::New if !self.is_fresh(vm) => {
                return Err(Problem::new(ProblemCode::Invalid, STALE_ID));
            }
            IdState::New => {}
            IdState::Known(_) | IdState::Buried => return Err(StoreError::Exists.into()),
        }
        let backups = self.deps.late.backups()?;
        let backup = backups.check_access(permit, &access).await?;
        // The rights were checked for this one, and not for another that has the name after the news.
        let project = project_named(self.deps.late.fleet()?.roster().policy(), &project)?;
        hear_of_project(&self.deps, &project.name).await?;

        let here = settings::Here::now(&self.deps)?;
        let levels = here.levels(&project.name);
        let mut completed = settings::complete_to_run(&spec, Asker::Person, &levels)?;
        if !same_identity {
            completed = completed.for_clone();
        }
        let sizes: BTreeMap<_, _> = (completed.spec.disks.iter())
            .map(|(name, disk)| (name, disk.size.filter(|_| disk.source == DiskSource::Blank)))
            .collect();
        let fits = backup.disks.len() == sizes.len()
            && backup.disks.iter().all(|(name, bytes)| {
                let size = sizes.get(name).copied().flatten();
                size.is_some_and(|size| size >= needed(*bytes))
            });
        if !fits {
            let disks = backup.disks.iter();
            let disks: Vec<_> = disks
                .map(|(name, bytes)| format!("{name} with {} GiB", needed(*bytes)))
                .collect();
            let detail = format!(
                "the VM needs just the disks of the backup, each blank and large enough: {}",
                disks.join(", ")
            );
            return Err(Problem::new(ProblemCode::Invalid, detail));
        }
        let identity = GuestIdentity::from(identity);
        if same_identity {
            self.check_identity(&backup, &identity).await?;
        }
        if let Err(refusal) = self.check_storage(&completed.spec).await? {
            return Err(Problem::new(ProblemCode::NoCapacity, refusal.reason));
        }
        let nothing = BTreeMap::new();
        let mut definition = self.define(completed, None, None, BTreeMap::new(), &nothing)?;
        definition.identity = if same_identity {
            let same = mint(Some(&identity), &definition.spec, &mut rand::rng());
            same.back_in_time(&mut rand::rng())
        } else {
            mint_copy(&identity, &definition.spec, &mut rand::rng())
        };
        let over = self.over_limit(None, &definition, &levels).await?;
        if !over.is_empty() {
            return Err(Problem::unprocessable(over));
        }
        let part = self.part_of(&mut definition, &levels).await?;
        let new = NewVm {
            id: vm,
            name,
            project,
            definition,
            asked_by,
            body,
        };
        let new = New {
            vm: new,
            chain: OwnerChain::new(creator, vm, self.deps.node.id),
            labels,
            source: None,
            how: backup.how,
            had_agent: None,
            agent_user: None,
        };
        let door = access.door.clone();
        let sent_to = door.clone();
        backups.accept_key(permit, access).await?;
        let restore = move |define| VmOp::Restore {
            vm,
            backup: backup.id,
            door,
            define,
            exists: false,
        };
        let made = self.make(new, &part, &here.roster, restore).await;
        if made.is_err() {
            backups.forget_key(&sent_to);
        }
        made?;
        self.created(vm).await
    }

    /// No two guests may be the same one.
    async fn check_identity(
        &self,
        backup: &Backup,
        identity: &GuestIdentity,
    ) -> Result<(), Problem> {
        let another = "restore it without the identity, which makes a new one";
        if matches!(backup.origin, BackupOrigin::Member | BackupOrigin::Unknown) {
            let detail = format!(
                "the node {} that made the backup is still in the fleet, so the VM may run there with \
                 the same identity",
                backup.made_by
            );
            let hint = format!("{another}; or remove the node from the fleet if it is gone");
            return Err(conflict(detail).with_hint(hint));
        }
        let rows = self.rows().await?.into_iter().map(|stored| stored.record);
        let same = |row: &VmRow| {
            row.id == backup.vm || row.definition.identity.smbios_uuid == identity.smbios_uuid
        };
        if let Some(row) = rows.into_iter().find(same) {
            let detail = format!("the VM {} on this node has this identity", row.name);
            return Err(conflict(detail).with_hint(another));
        }
        Ok(())
    }
}
