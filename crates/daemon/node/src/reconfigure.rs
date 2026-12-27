//! Changes of a VM that exists, and copies of it.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use berth_api::{Applied, CloneVm, DesiredPower, EventAction, Problem, ProblemCode, Vm, VmCreated};
use berth_auth::{OwnerChain, Permit, Privilege, Signed};
use berth_caps::{Cap, CapSet, Granted};
use berth_fleet_core::{Roster, VmRecord};
use berth_node_core::{HostPort, Ledger, LedgerError, LedgerState};
use berth_ops::{Define, OwnVolume, VmOp};
use berth_privd_proto::UnitState;
use berth_service::{
    About, Growth, HOW_TO_OVERRIDE, KeptVolume, WriteOptions,
    projects::{hear_of_project, project_named},
    settings,
};
use berth_spec::{
    CompleteSpec, Completed, CpuSpec, DiskSource, FieldError, ImageRef, Level, PlacementRequire,
    PlacementSpec, SpecChange, VmSpec, code, mint_copy,
};
use berth_store::{Expect, StoreError, Version, Versioned};
use berth_types::{Blake3, Generation, GiB, HowTaken, Labels, LoginName, Name, Reach, VmId};
use serde_json::{Value, json};

use crate::{
    Node,
    admission::{IdState, NewVm, STALE_ID, sign, store_new},
    asked_by,
    backups::how_left,
    definition::{no_capacity, unprocessable},
    internal,
    limits::PartOf,
    operations::{Change, PATIENCE, event, locked},
    records::{
        AgentSetup, Before, Definition, DiskRow, Inherited, Made, RunningAs, VmRow, addresses,
        grown, needs, recorded_hash,
    },
};

/// A version that was never given out cannot be the current one.
pub fn version(resource_version: &str) -> Result<Version, Problem> {
    let version = resource_version.parse().map(Version);
    version.map_err(|_| Problem::from(StoreError::Stale))
}

/// Whether the caller may change a VM that somebody else looks after.
pub fn check_manager(row: &VmRow, options: &WriteOptions) -> Result<(), Problem> {
    match (&row.manager, &options.manager) {
        (Some(manager), caller)
            if caller.as_ref() != Some(manager) && !options.overrides(manager) =>
        {
            let detail = format!("{manager} manages this VM");
            Err(Problem::new(ProblemCode::ManagedByOther, detail).with_hint(HOW_TO_OVERRIDE))
        }
        (None, Some(manager)) if !options.adopt => {
            let detail = format!("the VM exists, and {manager} did not make it");
            Err(Problem::new(ProblemCode::ExistsUnmanaged, detail))
        }
        _ => Ok(()),
    }
}

/// The parts of a spec that a running VM was started with. The pattern names every field, so that a
/// new one does not compile before somebody has decided whether it waits for a restart.
fn hardware(spec: &VmSpec) -> [(&'static str, Value); 7] {
    let VmSpec {
        arch,
        cpu:
            CpuSpec {
                vcpus,
                model,
                nested,
                // systemd gives a VM that runs its new part at once.
                weight: _,
            },
        memory,
        firmware,
        disks,
        nics,
        cloud_init,
        // Counts only when the VM is made.
        agent: _,
        // `berth-vmctl` reads it when the VM stops.
        stop: _,
        // berthd acts on these by itself, whatever the VM was started with.
        run_strategy: _,
        autostart: _,
        ttl_seconds: _,
        on_expire: _,
        protected: _,
        placement:
            PlacementSpec {
                profile: _,
                target: _,
                require:
                    PlacementRequire {
                        backend: _,
                        arch: _,
                        node_labels: _,
                        not_on: _,
                        // The VM may have them already.
                        capabilities: _,
                    },
                prefer: _,
            },
        delegate: _,
    } = spec;
    [
        ("arch", json!(arch)),
        ("cloudInit", json!(cloud_init)),
        (
            "cpu",
            json!({ "vcpus": vcpus, "model": model, "nested": nested }),
        ),
        ("disks", json!(disks)),
        ("firmware", json!(firmware)),
        ("memory", json!(memory)),
        ("nics", json!(nics)),
    ]
}

/// The fields of the hardware that differ, as paths. Each spec comes with what a VM of it has.
pub fn hardware_changes(
    from: (&CompleteSpec, &Granted),
    to: (&CompleteSpec, &Granted),
) -> Vec<String> {
    let mut paths = Vec::new();
    for ((field, from), (_, to)) in hardware(from.0).into_iter().zip(hardware(to.0)) {
        differences(&from, &to, field.to_owned(), &mut paths);
    }
    if !extras(from).is_subset(&to.1.caps) || !extras(to).is_subset(&from.1.caps) {
        paths.push("placement.require.capabilities".to_owned());
    }
    paths
}

/// What the VM has, and could do without if nobody asked for it. Its hardware shows each of these.
fn extras((spec, has): (&CompleteSpec, &Granted)) -> CapSet {
    let mut spec = spec.clone();
    spec.placement_mut().require.capabilities.clear();
    let wishes = spec.needs().wishes.into_keys();
    wishes.filter(|cap| has.caps.contains(cap)).collect()
}

fn differences(from: &Value, to: &Value, path: String, paths: &mut Vec<String>) {
    match (from, to) {
        (Value::Object(from), Value::Object(to)) => {
            let added = to.keys().filter(|key| !from.contains_key(*key));
            for key in from.keys().chain(added) {
                let field = |object: &serde_json::Map<_, _>| object.get(key).cloned();
                let (from, to) = (field(from), field(to));
                let path = format!("{path}.{key}");
                differences(
                    &from.unwrap_or_default(),
                    &to.unwrap_or_default(),
                    path,
                    paths,
                );
            }
        }
        _ if from != to => paths.push(path),
        _ => {}
    }
}

/// What a VM has of a change that its host refused.
fn kept_fields(old: &CompleteSpec, after: &CompleteSpec) -> Vec<String> {
    let mut paths = Vec::new();
    differences(&json!(old), &json!(after), String::new(), &mut paths);
    let fields = paths.iter().map(|path| path.trim_start_matches('.'));
    fields.map(str::to_owned).collect()
}

/// What cannot change without making another VM of it.
fn check_fixed(from: &Definition, to: &CompleteSpec) -> Result<(), Problem> {
    let old = &from.spec;
    let mut fields = Vec::new();
    let mut fixed = |path: String, same: bool, message: &str| {
        if !same {
            fields.push(FieldError {
                path,
                code: code::CONFLICT.to_owned(),
                message: message.to_owned(),
            });
        }
    };
    let never = "cannot change after the VM was made";
    fixed("arch".into(), old.arch == to.arch, never);
    fixed(
        "placement.profile".into(),
        old.placement.profile == to.placement.profile,
        never,
    );
    fixed(
        "placement.require.backend".into(),
        old.placement.require.backend == to.placement.require.backend
            || to.placement.require.backend.as_ref().is_none_or(|id| {
                from.abi
                    .as_ref()
                    .is_some_and(|pin| pin.backend == id.as_str())
            }),
        "a placement edit cannot change the VM's virtual hardware",
    );
    fixed("delegate".into(), old.delegate == to.delegate, never);
    fixed(
        "agent.install".into(),
        old.installs_agent() == to.installs_agent(),
        "counts only when the VM is made; install the package berth-agent in the guest, or remove \
         it there",
    );
    for (name, disk) in &to.disks {
        let Some(before) = old.disks.get(name) else {
            continue;
        };
        let path = |field: &str| format!("disks.{name}.{field}");
        let another = "belongs to the data on the disk; add a disk with another name";
        fixed(path("source"), disk.source == before.source, another);
        fixed(path("storage"), disk.storage == before.storage, another);
        let Some(size) = from.disks.get(name).and_then(|row| row.size) else {
            continue;
        };
        let is_smaller = disk.size != before.size && disk.size < Some(size);
        let message = format!("the disk has {size} GiB, and nothing makes a disk smaller");
        fixed(path("size"), !is_smaller, &message);
    }
    if fields.is_empty() {
        return Ok(());
    }
    Err(Problem::unprocessable(fields))
}

/// The home node set aside what a guest may have for the VM, and gives it to others once that is
/// over. So no change lets the VM exist for longer, whoever makes it.
fn check_lease(row: &VmRow, new: &CompleteSpec) -> Result<(), Problem> {
    let evidence = row.evidence.as_ref();
    let Some(lease) = evidence.and_then(|evidence| evidence.lease.as_ref()) else {
        return Ok(());
    };
    let (old, new) = (row.spec().deleted_after(), new.deleted_after());
    let most = match lease.peek_unverified() {
        Ok(lease) => lease.demand.ttl_seconds,
        Err(_) => old,
    };
    let fits = most.is_none_or(|most| new.is_some_and(|new| new <= most));
    if fits || new == old {
        return Ok(());
    }
    let most = most.unwrap_or_default();
    let detail = format!(
        "a guest made this VM, and its grant lets the VM exist for {most} seconds; \
         a clone of the VM can stay"
    );
    Err(Problem::new(ProblemCode::Forbidden, detail))
}

/// A VM to be made from something that is on this node already.
pub struct New {
    pub vm: NewVm,
    pub chain: OwnerChain,
    pub labels: Labels,
    /// The VM that it copies, as it was looked at.
    pub source: Option<(VmId, Version)>,
    /// How its disks were left.
    pub how: HowTaken,
    /// What is known of the agent in the guest.
    pub had_agent: Option<bool>,
    pub agent_user: Option<LoginName>,
}

impl Node {
    /// Changes labels, manager and spec. Returns once the host has the new launch file, or after a
    /// while with the operation as the VM's lock.
    pub async fn write(
        self: &Arc<Self>,
        permit: &Permit,
        labels: Option<Labels>,
        change: SpecChange<'_>,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        let options = options.permitted_by(permit);
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        if let Some(expected) = &options.if_match
            && version(expected)? != stored.version
        {
            return Err(StoreError::Stale.into());
        }
        check_manager(&stored.record, &options)?;
        let units = self.units().await?;
        let unit = units.iter().find(|unit| unit.vm == vm);
        let unit = unit.filter(|unit| !unit.vmm.is_down());

        let old = &stored.record;
        let mut row = old.clone();
        let (mut kept, mut part) = (Vec::new(), None);
        if options.release {
            row.manager = None;
        } else {
            row.manager = options.manager.clone().or(row.manager);
            row.labels = labels.unwrap_or(row.labels);
            let (here, before) = (settings::Here::now(&self.deps)?, old.definition.completed());
            let levels = here.levels_of(&old.project);
            let completed = settings::changed(&before, change, Some(&old.chain), &levels)?;
            if !completed.spec.same_credentials(old.spec()) {
                permit.require_also(Privilege::VmCredentials)?;
            }
            if completed.spec.newly_nested(old.spec()) {
                permit.require_also(Privilege::VmNest)?;
            }
            let added = completed.spec.added_to(old.spec());
            if added.reach() == Some(Reach::All) {
                permit.require_also(Privilege::NetworkExpose)?;
            }
            if let Some(privilege) = settings::needed_for_end(old.spec(), &completed.spec) {
                permit.require_also(privilege)?;
            }
            if completed.spec == *old.spec() {
                row.definition.origins = completed.origins;
            } else {
                kept = self
                    .redefine(&mut row, completed, unit, &levels, None)
                    .await?;
                part = Some(self.part_of(&mut row.definition, &levels).await?);
            }
        }
        if !row.snapshots.is_empty()
            && (row.manager.is_some() || row.spec().deleted_after().is_some())
        {
            return Err(Problem::new(
                ProblemCode::Conflict,
                "delete local snapshots before adopting a VM or setting automatic deletion",
            ));
        }
        let redefined = row.definition != old.definition;
        if redefined && options.dry_run {
            let mut ledger = self.state().ledger.clone();
            self.hold_more(&mut ledger, &mut row, part.as_ref())?;
        }
        let changed = redefined || (&row.labels, &row.manager) != (&old.labels, &old.manager);
        if options.dry_run || !changed {
            let mut stored = Versioned {
                version: stored.version,
                record: row,
            };
            if let Some(unit) = unit.filter(|_| !options.dry_run) {
                // Whoever repeats a change may do so because the guest has not heard of it.
                self.grow_disks(vm, unit).await?;
                stored = self.row(vm).await?;
            }
            let object = self.view(stored, &units).await?;
            return Ok(Applied { changed, object });
        }
        self.carry_out(stored, row, kept, part, unit).await?;
        let object = self.view(self.row(vm).await?, &self.units().await?).await?;
        Ok(Applied { changed, object })
    }

    /// Writes down what became of a VM, and lets the host and the VMM have it. There is no `part` if
    /// the VM gets nothing that counts for its project.
    pub async fn carry_out(
        self: &Arc<Self>,
        stored: Versioned<VmRow>,
        mut row: VmRow,
        kept: Vec<KeptVolume>,
        part: Option<PartOf>,
        unit: Option<&UnitState>,
    ) -> Result<(), Problem> {
        let (vm, old) = (row.id, &stored.record);
        let redefined = row.definition != old.definition;
        // Whoever wants to delete the VM on a full disk has to do this first.
        let unprotects = old.spec().protected() && !row.spec().protected();
        let has_new_keys = row.spec().ssh_keys() != old.spec().ssh_keys();
        if let Some(lock) = old
            .lock
            .as_ref()
            .filter(|lock| redefined || lock.reason == crate::depart::REASON)
        {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let system = |row: &VmRow| Some(row.definition.system()?.volume);
        let next_system = system(&row);
        // If an earlier berthd did not note it, only the old definition tells.
        row.ran = old.has_run();
        if let Some(ran) = &mut row.ran
            && let Some(before) = system(old).filter(|before| ran.system == Some(*before))
            && next_system != Some(before)
        {
            // It is no less true if the change fails.
            self.remember(before, ran, false).await?;
            // Others may run it before it comes back.
            ran.system = None;
        }

        // A definition that this host cannot run reaches it with the next start that works.
        let runs_here = self.keeps_hardware(&row, &row.definition);
        let op = if redefined && !row.definition.applied && runs_here {
            let is_down = unit.is_none();
            let define = Define {
                undo: is_down && old.definition.applied,
                drop: if is_down { row.to_drop() } else { Vec::new() },
                ..row.definition.since(Some(&old.definition))
            };
            Some(VmOp::Reconfigure { vm, define })
        } else {
            // The host may still have the launch file of another definition, and when it boots, it asks
            // nobody. Such a VM is started by berthd.
            let autostart = row.spec().autostart().filter(|_| row.definition.applied);
            let is_new = redefined && autostart != old.spec().autostart();
            is_new.then_some(VmOp::Autostart { vm, autostart })
        };
        let (version, now) = (stored.version, self.deps.clock.now());
        let (name, has_new_name) = (old.name.clone(), row.name != old.name);
        let begun = if let Some(mut op) = op {
            // Others may know the VM by its new name already, so that stays whatever the host says.
            let before = (!has_new_name).then(|| self.before(old, &row.definition));
            let mut before = before.transpose()?;
            let ids: Vec<_> = kept.iter().map(|volume| volume.id).collect();
            if let Some(before) = &mut before {
                before.definition.hand_over(&ids);
            }
            let node = self.clone();
            let begun = self.begin(vm, Some(version), move |stored| {
                node.hold_more(&mut node.state().ledger, &mut row, part.as_ref())?;
                if row.must_claim {
                    op.forget_autostart();
                }
                *stored = row;
                Ok(Change { op, before, kept })
            });
            Some(begun.await?)
        } else {
            let node = self.clone();
            let write = self.deps.store.write(move |tx| {
                if redefined {
                    node.hold_more(&mut node.state().ledger, &mut row, part.as_ref())?;
                }
                if unprotects {
                    tx.use_reserve();
                }
                node.keep_volumes(tx, &kept)?;
                if !node.take_name(tx, &name, &row)? {
                    tx.append_event(event(&row, now, EventAction::Updated, "updated"))?;
                }
                tx.put(&row, Expect::Version(version))?;
                node.hold_as_in(tx, &row);
                Ok(())
            });
            if let Err(error) = write.await {
                self.hold_as_recorded(vm).await;
                return Err(error.into());
            }
            None
        };
        if let Some(begun) = begun {
            let patience = Duration::from_millis(PATIENCE.0);
            let _ = tokio::time::timeout(patience, begun.done).await;
            if let Some(mut problem) = self.failure(begun.operation.id).await? {
                // Somebody may have deleted the VM since, which is not why this failed.
                let now = self.row(vm).await.ok();
                let kept = now.map(|now| kept_fields(old.spec(), now.record.spec()));
                let kept = kept.unwrap_or_default();
                if has_new_name {
                    problem = problem.with_hint(
                        "the VM has the new name; its guest gets it when berth starts the VM the \
                         next time, or if you repeat this",
                    );
                } else if !kept.is_empty() {
                    let kept = format!("the VM has this of the change: {}", kept.join(", "));
                    let hint = problem.hint.into_iter().chain([kept]);
                    problem.hint = Some(hint.collect::<Vec<_>>().join("; "));
                }
                return Err(problem);
            }
        }
        if let Some(unit) = unit {
            if has_new_keys {
                self.tell_keys(vm, unit).await;
            }
            self.grow_disks(vm, unit).await?;
        }
        self.changed.notify_one();
        Ok(())
    }

    /// Whether this host can run the VM with the hardware that its guest knows.
    fn keeps_hardware(&self, row: &VmRow, definition: &Definition) -> bool {
        let known = definition.abi.as_ref();
        let pin = self.check_hardware(row.id, &row.name, definition, known);
        pin.is_ok_and(|pin| known.is_none_or(|known| *known == pin))
    }

    /// Whether a new weight reaches the host before the VM starts again, or the VM is off and its
    /// next start brings it along. The launch file is the only way there.
    fn weighs_at_once(&self, row: &VmRow, next: &Definition, runs: bool) -> bool {
        let before = &row.definition;
        if hardware_changes((&before.spec, &before.has), (&next.spec, &next.has)).is_empty() {
            (!runs && !before.applied) || self.keeps_hardware(row, next)
        } else {
            !runs || (self.check_hardware(row.id, &row.name, next, before.abi.as_ref())).is_ok()
        }
    }

    /// Takes what the VM needs from the ledger, before a new definition counts on it.
    pub fn hold_more(
        &self,
        ledger: &mut Ledger,
        row: &mut VmRow,
        part: Option<&PartOf>,
    ) -> Result<(), Problem> {
        let ports = self.resize(ledger, row, part).map_err(no_capacity)?;
        row.definition.forwards = addresses(&ports);
        Ok(())
    }

    /// A VM that has to claim its CPUs and memory gets them if they are free. If not, it can still be
    /// changed: its owner may want it to need less, or to delete it.
    pub fn resize(
        &self,
        ledger: &mut Ledger,
        row: &mut VmRow,
        part: Option<&PartOf>,
    ) -> Result<Vec<HostPort>, LedgerError> {
        let now = self.deps.clock.monotonic();
        self.follow_owner(ledger);
        if row.must_claim && !row.is_over(self.deps.clock.now()) {
            row.must_claim = false;
            if let Ok(ports) = ledger.resize(&row.id, &row.demand(part), now) {
                return Ok(ports);
            }
            row.must_claim = true;
        }
        ledger.resize(&row.id, &row.demand(part), now)
    }

    /// For a VM that is about to start with its definition.
    pub fn hold_all(&self, row: &mut VmRow) -> Result<(), Problem> {
        if row.must_claim {
            row.must_claim = false;
            self.hold_more(&mut self.state().ledger, row, None)?;
        }
        Ok(())
    }

    /// Whether a VM could start again as it is. Takes nothing for that yet.
    pub fn check_restart(&self, row: &VmRow) -> Result<(), Problem> {
        let mut row = row.clone();
        if row.must_claim {
            row.must_claim = false;
            let mut ledger = self.state().ledger.clone();
            self.hold_more(&mut ledger, &mut row, None)?;
        }
        self.refreshed(&mut row, false, None).map(drop)
    }

    /// Returns the disks that are no longer the VM's: the caller makes volumes of them, in the step in
    /// which the change becomes true. What a guest wrote is never lost with a change.
    async fn redefine(
        &self,
        row: &mut VmRow,
        mut completed: Completed,
        unit: Option<&UnitState>,
        levels: &[Level<'_>],
        growth: Option<Growth>,
    ) -> Result<Vec<KeptVolume>, Problem> {
        let mut old = row.definition.clone();
        let spec = &completed.spec;
        check_fixed(&old, spec)?;
        let running = unit.and_then(|unit| row.running_as(unit));
        let mut returning = Vec::new();
        for (name, disk) in &spec.disks {
            if old.disks.contains_key(name) {
                continue;
            }
            if let Some(kept) = running.as_ref().and_then(|had| had.disk(name, disk)) {
                returning.push((name.clone(), kept));
                continue;
            }
            if let DiskSource::Image(ImageRef::Name(image)) = &disk.source {
                let message = format!(
                    "a new disk names its image by the digest, sha256:…, which `berth image show \
                     {image} -o json` prints"
                );
                let path = format!("disks.{name}.source");
                return Err(unprocessable(path, code::REQUIRED, message));
            }
        }
        // The field that would have to be another one if the time of the VM is over already.
        let new_end = if spec.ttl_seconds != old.spec.ttl_seconds {
            Some("ttlSeconds")
        } else {
            (spec.on_expire() != old.spec.on_expire()).then_some("onExpire")
        };
        check_lease(row, spec)?;
        let volumes = self.existing_volumes(spec, &row.project, Some(row.id));
        let mut volumes = volumes.await?;
        for volume in volumes.values_mut() {
            let growth = growth.filter(|growth| growth.volume == volume.id);
            volume.size = growth.map_or(volume.size, |growth| growth.size);
        }
        if !returning.is_empty() {
            // The guest may still see the old size when the volume grew while it was out of the spec.
            let storage = self.deps.late.storage()?;
            let kept = storage.volumes(&self.itself()).await?;
            for (name, disk) in returning {
                let kept = kept.iter().find(|volume| volume.status.id == disk.volume);
                let kept = kept.ok_or_else(|| internal(format!("no volume for disk {name}")))?;
                if Some(kept.spec.size) > disk.size {
                    completed.spec.grow_disk(&name, kept.spec.size);
                }
            }
        }
        let pins = old.pins.clone();
        let mut next = self.define(completed, Some(&old), running.as_ref(), pins, &volumes)?;
        self.keep_cards(Some(row), &mut next).await?;
        let over = self.over_limit(Some(&old), &next, levels).await?;
        if !over.is_empty() {
            return Err(Problem::unprocessable(over));
        }
        // One that comes back can be larger too.
        let mut before = (running.as_ref()).map_or_else(BTreeMap::new, |had| had.disks.clone());
        before.extend(old.disks.clone());
        let grown = grown(&before, &next.disks);
        self.check_growth(&next, &grown)?;
        let changes = hardware_changes((&old.spec, &old.has), (&next.spec, &next.has));
        let hardware = !changes.is_empty() || !grown.is_empty();
        next.generation = Generation(old.generation.0 + u64::from(next.spec != old.spec));
        next.runtime = old.runtime;
        // Where this berth cannot give the VM its hardware, the host can still start it from the file
        // that it has, and berthd names the new time whenever it stops the VM.
        let new_stop = old.spec.stop != next.spec.stop;
        let new_weight = old.spec.cpu_weight() != next.spec.cpu_weight();
        let for_host = (new_stop || new_weight) && self.keeps_hardware(row, &next);
        if new_weight && !self.weighs_at_once(row, &next, running.is_some()) {
            let message = "this version of berth cannot make the VM as its guest knows it, and so \
                           cannot tell the host about another weight";
            return Err(unprocessable("cpu.weight", code::CONFLICT, message));
        }
        let needs_launch = hardware || for_host;
        next.applied = old.applied && !needs_launch;
        next.unchecked.clone_from(&old.unchecked);
        if hardware && next.unchecked.is_none() {
            next.unchecked = Some(Box::new(RunningAs::of(&old)));
        }
        if needs_launch {
            next.launch = row.next_launch();
        }
        if !self.cannot_run(&next).0.is_empty() {
            // The owner of a VM that this host cannot run any more may still change it. The next
            // start asks again.
            match self.platform.offer_for(&next) {
                Ok(offer) => offer
                    .refuse_more(&old.needs(), &next.needs())
                    .into_result()?,
                Err(_)
                    if !hardware
                        && next.needs() == old.needs()
                        && (next.spec.autostart().is_none()
                            || next.spec.autostart() == old.spec.autostart()) => {}
                Err(rejected) => return Err(rejected.into()),
            }
            if !next.applied && next.spec.autostart().is_some() && old.spec.autostart().is_none() {
                let message = "the host cannot be asked for this while a change of the VM waits until \
                               the host can run it";
                return Err(unprocessable("autostart", code::CONFLICT, message));
            }
        } else if next.unchecked.is_some() {
            next.runtime = self.platform.runtime;
            next.abi = Some(self.check_hardware(row.id, &row.name, &next, old.abi.as_ref())?);
            next.unchecked = None;
        }

        let known = next.volumes();
        let is_known = |own: &OwnVolume| known.iter().any(|known| known.id == own.id);
        // A disk that a VM got while it runs is empty until it starts again.
        let was_seen =
            |disk: &DiskRow| (running.as_ref()).is_none_or(|running| running.has_disk(disk));
        let left = (old.disks.iter()).filter(|(_, disk)| !is_known(&disk.own()) && was_seen(disk));
        let kept: Vec<_> = left.filter_map(|(name, _)| row.as_volume(name)).collect();
        let ids: Vec<_> = kept.iter().map(|volume| volume.id).collect();
        old.hand_over(&ids);
        let gone = old.volumes().into_iter().filter(|own| !is_known(own));
        let (of_others, own): (Vec<_>, Vec<_>) = gone.partition(|own| own.keep);
        row.unused.extend(own);
        row.drop.extend(of_others);
        row.drop.retain(|own| !is_known(own));
        row.running = running;
        row.definition = next;
        if let Some(field) = new_end
            && row.is_over(self.deps.clock.now())
        {
            return Err(unprocessable(field, code::OUT_OF_RANGE, row.time_is_over()));
        }
        row.signed = self.signed_with(row, row.spec())?;
        Ok(kept)
    }

    /// The host makes any file longer. How large a disk on an image is, only a VMM can write down,
    /// and only on a disk that it may write.
    fn check_growth(&self, next: &Definition, grown: &BTreeMap<Name, GiB>) -> Result<(), Problem> {
        for name in grown.keys() {
            if next.disks.get(name).is_none_or(|row| row.base.is_none()) {
                continue;
            }
            let path = format!("disks.{name}.size");
            Self::check_image_growth(self.platform.offer_for(next)?, &path)?;
            if next.spec.disks.get(name).is_some_and(|disk| disk.read_only) {
                let message = "a disk on an image cannot grow while it is readOnly";
                return Err(unprocessable(path, code::CONFLICT, message));
            }
        }
        Ok(())
    }

    fn check_image_growth(offer: &berth_caps::Offer, path: &str) -> Result<(), Problem> {
        let can = offer.has(Cap::DiskGrow);
        can.map_err(|why| Problem::unsupported(vec![FieldError::unsupported(path, why)]))
    }

    /// What the storage service asks before it makes a volume larger.
    pub async fn grow_volume(
        self: &Arc<Self>,
        growth: Growth,
        dry_run: bool,
    ) -> Result<(), Problem> {
        let uses = |stored: &Versioned<VmRow>| {
            let mut disks = stored.record.definition.disks.values();
            disks.any(|disk| disk.volume == growth.volume)
        };
        let stored = self.rows().await?.into_iter().find(uses);
        if growth.is_on_image {
            let offer = match &stored {
                Some(stored) => self.platform.offer_for(&stored.record.definition)?,
                None => {
                    let mut needs = berth_caps::Needs::default();
                    needs.ask(Cap::DiskGrow, "size");
                    self.platform.select(&needs, None)?
                }
            };
            Self::check_image_growth(offer, "size")?;
        }
        let Some(stored) = stored else {
            return Ok(());
        };
        let unit = self.unit(stored.record.id).await?;
        let mut row = stored.record.clone();
        let (here, mut completed) = (settings::Here::now(&self.deps)?, row.definition.completed());
        let levels = here.levels_of(&row.project);
        let unit = unit.as_ref();
        // The spec says how large a disk is that was the VM's own, although it is a volume by now.
        for (name, _) in
            (row.definition.disks.iter()).filter(|(_, disk)| disk.volume == growth.volume)
        {
            completed.spec.grow_disk(name, growth.size);
        }
        let kept = self.redefine(&mut row, completed, unit, &levels, Some(growth));
        let kept = kept.await?;
        if row.definition == stored.record.definition {
            // The VM is as it was, but its guest may not have heard of an earlier growth.
            return match unit.filter(|_| !dry_run) {
                Some(unit) => self.grow_disks(stored.record.id, unit).await,
                None => Ok(()),
            };
        }
        let part = self.part_of(&mut row.definition, &levels).await?;
        if dry_run {
            let mut ledger = self.state().ledger.clone();
            return self.hold_more(&mut ledger, &mut row, Some(&part));
        }
        self.carry_out(stored, row, kept, Some(part), unit).await
    }

    pub fn signed_with(
        &self,
        row: &VmRow,
        spec: &CompleteSpec,
    ) -> Result<Signed<VmRecord>, Problem> {
        let record = row.signed.peek_unverified()?;
        sign(
            self,
            &VmRecord {
                name: row.name.clone(),
                spec_hash: recorded_hash(&row.digest_key, spec),
                ..record
            },
        )
    }

    /// What the VM is if the host does not get its new definition.
    fn before(&self, old: &VmRow, new: &Definition) -> Result<Before, Problem> {
        let mut before = Before::of(old);
        let kept = settings::after_failure(&old.definition.completed(), &new.completed());
        if kept.spec != *old.spec() {
            before.signed = self.signed_with(old, &kept.spec)?;
            before.definition.generation = new.generation;
        }
        before.definition.spec = kept.spec;
        before.definition.origins = kept.origins;
        Ok(before)
    }

    /// Copies a VM that is stopped. The copy has an identity of its own and none of the grants, and
    /// waits for somebody to start it.
    pub async fn copy(
        self: &Arc<Self>,
        permit: &Permit,
        clone: CloneVm,
        seen: &str,
    ) -> Result<VmCreated, Problem> {
        let source = permit.vm_id()?;
        permit.require_also(Privilege::VmCredentials)?;
        let vm = clone
            .id
            .ok_or_else(|| internal("a clone reached the node without an id"))?;
        let principal = permit
            .principal()
            .ok_or_else(|| internal("nobody asks for this VM"))?;
        let creator = principal
            .creator(self.deps.late.fleet()?.roster().policy())
            .ok_or_else(|| {
                let detail = "nobody would answer for the copy: a guest cannot copy a VM";
                Problem::new(ProblemCode::Forbidden, detail)
            })?;
        let asked_by = asked_by(principal)?;
        let body = serde_json::to_vec(&(source, &clone));
        let body = Blake3::of(&body.map_err(|error| internal(error.to_string()))?);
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
        let stored = self.row(source).await?;
        if let Some(lock) = &stored.record.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        if version(seen)? != stored.version {
            return Err(StoreError::Stale.into());
        }
        if self.unit(source).await?.is_some() {
            let detail = "only a stopped VM can be copied";
            return Err(Problem::new(ProblemCode::Conflict, detail));
        }
        let original = &stored.record;
        if !original.definition.applied {
            // It may have disks that nobody has made yet.
            let detail = "a change of the VM waits for its next start; start it once, then copy it";
            return Err(Problem::new(ProblemCode::Conflict, detail));
        }
        let project = clone.project.as_ref().unwrap_or(&original.project.name);
        // The rights were checked for this one, and not for another that has the name after the news.
        let project = project_named(self.deps.late.fleet()?.roster().policy(), project)?;
        hear_of_project(&self.deps, &project.name).await?;
        let here = settings::Here::now(&self.deps)?;
        let mut definition = self.duplicate(&original.definition);
        let levels = here.levels(&project.name);
        let mut over = self.over_limit(None, &definition, &levels).await?;
        for field in over.iter_mut().filter(|field| field.path == "ttlSeconds") {
            // The request has no such field.
            field.message += "; a copy has the lifetime of the VM that it is made from";
        }
        if !over.is_empty() {
            return Err(Problem::unprocessable(over));
        }
        if let Err(refusal) = self.check_pools(definition.space_for_copy()?).await? {
            return Err(Problem::new(ProblemCode::NoCapacity, refusal.reason));
        }
        let part = self.part_of(&mut definition, &levels).await?;
        let new = NewVm {
            id: vm,
            name: clone.name,
            project,
            definition,
            asked_by,
            body,
        };
        let seeded = new.definition.agent == AgentSetup::OnSeed
            && new.definition.agent != original.definition.agent;
        let new = New {
            vm: new,
            chain: OwnerChain::new(creator, vm, self.deps.node.id),
            labels: clone.labels,
            source: Some((source, stored.version)),
            how: how_left(original),
            had_agent: if seeded { None } else { original.had_agent },
            agent_user: if seeded {
                None
            } else {
                original.agent_user.clone()
            },
        };
        let copy = move |define| VmOp::Clone {
            vm,
            source,
            define,
            start: false,
        };
        self.make(new, &part, &here.roster, copy).await?;
        self.created(vm).await
    }

    /// Begins an operation that makes a VM on this node, which nobody but the node decides about. The
    /// VM waits for somebody to start it.
    pub async fn make(
        self: &Arc<Self>,
        new: New,
        part: &PartOf,
        roster: &Arc<Roster>,
        op: impl FnOnce(Define) -> VmOp,
    ) -> Result<(), Problem> {
        let New {
            vm: new,
            chain,
            labels,
            source,
            how,
            had_agent,
            agent_user,
        } = new;
        let vm = new.id;
        let begun = || Problem::new(ProblemCode::Conflict, "the same request has just begun");
        let taken = format!(
            "the project {} has a VM {} already",
            new.project.name, new.name
        );
        let (reservation, row) = self.hold(new, chain, part)?.map_err(no_capacity)?;
        let mut row = row.ok_or_else(begun)?;
        row.labels = labels;
        row.desired_power = DesiredPower::Stopped;
        row.inherited = Some(Inherited { how, after: None });
        row.had_agent = had_agent;
        row.agent_user = agent_user;
        let op = op(row.definition.since(None));
        let (operation, claim) = self.operation(&mut row, Change::from(op))?;
        let (for_store, lock) = (operation.clone(), row.lock.clone());
        let (now, at) = (self.deps.clock.monotonic(), self.deps.clock.now());
        {
            let ledger = &mut self.state().ledger;
            if ledger.state(&vm) == Some(LedgerState::Committed) {
                return Err(begun());
            }
            ledger.commit(&vm, &reservation, now).map_err(no_capacity)?;
        }
        let roster = roster.clone();
        let stored = self.deps.store.write(move |tx| {
            // The source must stay as it is until the copy is complete.
            if let Some((source, version)) = source {
                let current = tx.get::<VmRow>(&source.to_string())?;
                let current = current.filter(|current| current.version == version);
                let mut original = current.ok_or(StoreError::Stale)?.record;
                original.lock = lock;
                tx.put(&original, Expect::Version(version))?;
            }
            store_new(tx, &roster, at, &row, &for_store)
        });
        if let Err(error) = stored.await {
            self.state().ledger.release(&vm);
            return Err(match error {
                StoreError::Exists => Problem::new(ProblemCode::AlreadyExists, taken),
                error => error.into(),
            });
        }
        self.clone().run(operation, claim);
        Ok(())
    }

    /// The same disks with the same content, and nothing that tells one guest from another.
    fn duplicate(&self, original: &Definition) -> Definition {
        let Completed { mut spec, origins } = original.completed().for_clone();
        let mut disks = original.disks.clone();
        for (name, row) in &mut disks {
            let from = std::mem::replace(&mut row.volume, self.new_volume());
            if row.made == Made::Attached
                && let Some(disk) = spec.disks_mut().get_mut(name)
            {
                // The copy belongs to the new VM, which must not claim the volume by name.
                disk.source = DiskSource::Blank;
                disk.size = row.size;
            }
            row.made = Made::CopiedFrom(from);
        }
        // What the guest remembers of the original is on these disks, such as the generation ID by
        // which it notices that it is a copy.
        let mut needs = needs(&spec, &disks);
        needs.keep_all(&original.has);
        let has = Granted {
            caps: needs.caps.into_keys().collect(),
            unknown: needs.unknown.into_keys().collect(),
        };
        let agent = match original.agent {
            // Nothing is left that would keep the agent out, because the copy is set up anew.
            AgentSetup::OldSystem => self.agent_for(&spec, &origins, &has),
            agent => agent,
        };
        let is_set_up =
            original.seed.is_some() || spec.cloud_init.is_some() || agent == AgentSetup::OnSeed;
        Definition {
            generation: Generation(1),
            launch: Generation(1),
            identity: mint_copy(&original.identity, &spec, &mut rand::rng()),
            has,
            nvram: self.new_volume(),
            nvram_from: Some(original.nvram),
            seed: is_set_up.then(|| self.new_volume()),
            agent,
            disks,
            forwards: Vec::new(),
            pins: original.pins.clone(),
            abi: original.abi.clone(),
            unchecked: None,
            runtime: self.platform.runtime,
            applied: false,
            spec,
            origins,
        }
    }
}
