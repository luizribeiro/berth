use std::sync::Arc;

use roost_api::{
    AgentState, AgentStatus, Condition, DesiredPower, DiskStatus, EventAction, ForwardStatus, Kind,
    Metadata, MissingCapability, NicStatus, NodeSummary, OpKind, OwnerInfo, Problem, StopReason,
    StopRecord, Vm, VmStatus,
};
use roost_auth::PolicyKind;
use roost_caps::Cap;
use roost_node_core::starts_again;
use roost_ops::host_problem;
use roost_privd_proto::{ActiveState, CoreRequest, HostReply, RefusalKind, UnitState};
use roost_spec::{CpuModel, RunStrategy, VmPhase};
use roost_store::{Expect, Versioned};
use roost_types::{
    DeviceSlot, Incarnation, Millis, Name, NicReport, USUAL_CPU_WEIGHT, UnixMillis, VmId,
};

use crate::{
    Node,
    link::explain,
    operations::event,
    platform::unexpected,
    reconfigure::hardware_changes,
    records::{Definition, RunningAs, VmRow, grown, needs, user_data_digest},
    usage::IDLE,
};

/// Why a VM is down, and whether its record says so.
pub struct NotedStop {
    pub stop: Option<StopRecord>,
    pub is_written: bool,
}

fn nic_status(
    row: &VmRow,
    started: Option<&RunningAs>,
    heard: &[NicReport],
    agent: &AgentStatus,
) -> Vec<NicStatus> {
    // The guest sees a change from its next start on.
    let (spec, identity) = started.map_or((row.spec(), &row.definition.identity), |running| {
        (&running.spec, &running.identity)
    });
    let status = |name: &Name| {
        let mac = *identity.macs.get(&DeviceSlot::nic(name))?;
        let card = heard.iter().find(|card| card.mac == mac);
        let addresses = card.map(|card| card.addresses.clone());
        // One that is still starting may be about to get some.
        let has_booted = agent.state == AgentState::Ready;
        Some(NicStatus {
            name: name.clone(),
            mac,
            addresses: addresses.filter(|addresses| has_booted || !addresses.is_empty()),
        })
    };
    spec.nics().keys().filter_map(status).collect()
}

fn failed_condition(kind: &str, message: impl Into<String>, since: UnixMillis) -> Condition {
    Condition {
        kind: kind.into(),
        ok: false,
        message: message.into(),
        since,
    }
}

fn disk_status(
    row: &VmRow,
    earlier: Option<&RunningAs>,
    conditions: &mut Vec<Condition>,
) -> Vec<DiskStatus> {
    let definition = &row.definition;
    let status = |(name, spec): (&Name, &roost_spec::DiskSpec)| {
        let serial = definition
            .identity
            .disk_serials
            .get(&DeviceSlot::disk(name))?;
        let disk = definition.disks.get(name);
        let volume = disk.filter(|disk| disk.own().keep);
        let mut size = disk.and_then(|disk| disk.size);
        // Only the VMM can grow an overlay. The host cannot read its header to tell
        // whether a writable start has taken place since the last growth.
        let read_only = spec.read_only
            || earlier.is_some_and(|run| {
                run.spec.disks.get(name).is_some_and(|disk| disk.read_only)
                    && disk.is_some_and(|disk| run.has_disk(disk))
            });
        if read_only
            && disk.is_some_and(|disk| disk.base.is_some())
            && let Some(wanted) = size.take()
        {
            conditions.push(failed_condition(
                "diskSize",
                format!(
                    "the guest may see less than {wanted} GiB while disk {name} is \
                     read-only. Start the VM with this disk writable to apply any growth"
                ),
                row.created_at,
            ));
        }
        Some(DiskStatus {
            name: name.clone(),
            serial: serial.clone(),
            size,
            volume: volume.map(|disk| disk.volume),
        })
    };
    row.spec().disks.iter().filter_map(status).collect()
}

fn pending_hardware(earlier: &RunningAs, definition: &Definition) -> Vec<String> {
    let mut changes = hardware_changes(
        (&earlier.spec, &earlier.has),
        (&definition.spec, &definition.has),
    );
    for name in grown(&earlier.disks, &definition.disks).into_keys() {
        let field = format!("disks.{name}.size");
        if !changes.contains(&field) {
            changes.push(field);
        }
    }
    changes
}

/// How a run ended.
struct End {
    stop: StopRecord,
    /// The guest shut down, by itself or for an idle stop, and nobody else ended the VMM.
    by_guest: bool,
}

impl From<StopRecord> for End {
    fn from(stop: StopRecord) -> Self {
        Self {
            stop,
            by_guest: false,
        }
    }
}

impl Node {
    pub async fn view(&self, stored: Versioned<VmRow>, units: &[UnitState]) -> Result<Vm, Problem> {
        let row = stored.record;
        let unit = units.iter().find(|unit| unit.vm == row.id);
        let running = unit.filter(|unit| !unit.vmm.is_down());
        // A run that began and ended since the last look at the VM is not in its record yet.
        let run = unit.and_then(|unit| unit.incarnation).or(row.last_run);
        // Asking the host waits for everything that the operations of all VMs ask it.
        let is_known = (row.knows_last_stop() && run == row.last_run) || self.is_heard(row.id);
        let stop = if running.is_some() || is_known {
            Ok(row.last_stop.clone())
        } else {
            let requested = row.desired_power == DesiredPower::Stopped;
            // An operation may have stopped the VM, and not have written that down yet.
            let end = self.end_of(&row, requested, row.lock.is_none()).await;
            end.map(|end| end.map(|end| end.stop))
        };
        let nodes = self.deps.late.fleet()?.node_facts();
        let node = nodes.get(&self.deps.node.id);
        let definition = &row.definition;
        let started = running
            .zip(row.running.as_ref())
            .filter(|(unit, started)| started.launch == unit.generation);
        let active = started.map(|(_, started)| started);
        let earlier = active.filter(|earlier| earlier.launch != definition.launch);
        let mut pending_restart =
            earlier.map_or_else(Vec::new, |run| pending_hardware(run, definition));
        let (heard, nics, from_link) = self.link_status(row.id, running);
        let incarnation = running.and_then(|unit| unit.incarnation);
        let mut agent = row.agent_status(incarnation, heard, self.deps.clock.now());
        let keys = definition.spec.ssh_keys();
        let guest_keys = running.map(|unit| self.guest_keys(unit, keys));
        agent.ssh_keys = guest_keys.filter(|_| !keys.is_empty());
        if let Some((unit, started)) = started {
            // An agent gets them as soon as it is ready.
            let is_coming = matches!(agent.state, AgentState::Starting | AgentState::Connected);
            if is_coming || self.took_keys(unit, keys) {
                pending_restart.retain(|path| path != "cloudInit.sshAuthorizedKeys");
            }
            self.add_unsupported_changes(unit, started, definition, &mut pending_restart);
        }
        let observed_generation = (started.filter(|_| !pending_restart.is_empty()))
            .map_or(definition.generation, |(_, started)| started.generation);
        let forwards = row.spec().forwards().zip(&definition.forwards);
        let mut conditions = self.definition_conditions(&row)?;
        let expires_at = row.expires_at();
        let nics = nic_status(&row, active, &nics, &agent);
        conditions.extend(from_link);
        self.runtime_conditions(&row, running, active, &mut conditions);
        let last_stop = stop.unwrap_or_else(|problem| {
            conditions.push(failed_condition(
                "lastStop",
                problem.detail,
                self.deps.clock.now(),
            ));
            row.last_stop.clone()
        });
        if let Some(damage) = unit.and_then(|unit| unit.damage.as_ref()) {
            conditions.push(failed_condition(
                "hostRecords",
                format!("{damage}; stop and start the VM"),
                self.deps.clock.now(),
            ));
        }
        let phase = self.phase(&row, unit, &mut conditions);
        let restarts_in = self.restarts_in(&row, running, last_stop.as_ref());
        let in_use = earlier.map_or(&definition.spec, |earlier| &earlier.spec);
        let shown = definition.completed().written_out();
        let status = VmStatus {
            phase,
            desired_power: row.desired_power,
            node: NodeSummary {
                id: self.deps.node.id,
                name: node.map_or_else(|| self.deps.node.name.clone(), |node| node.name.clone()),
            },
            observed_generation,
            incarnation,
            last_stop,
            disks: disk_status(&row, earlier, &mut conditions),
            nics,
            agent,
            forwards: forwards
                .map(|((nic, name, forward), host)| ForwardStatus {
                    nic: nic.clone(),
                    name: name.clone(),
                    protocol: forward.protocol,
                    host: *host,
                    guest_port: forward.guest_port,
                })
                .collect(),
            pending_restart,
            expires_at,
            restart_at: restarts_in.map(|time| self.deps.clock.now().after(time)),
            idle: self.idle(&row),
            delete_at: self.delete_at(&row),
            kept_longer: (running.is_none().then(|| self.kept_longer(&row))).flatten(),
            lock: row.lock,
            conditions,
            missing: self.missing(definition, earlier),
            cpu: (*in_use.cpu_model() == CpuModel::Host).then(|| self.platform.cpu.clone()),
            user_data_digest: user_data_digest(&row.digest_key, &definition.spec),
            abi: definition.abi.clone(),
            origins: shown.origins,
        };
        Ok(Vm {
            kind: Kind::Vm,
            metadata: Metadata {
                id: row.id.to_string(),
                name: row.name,
                project: Some(row.project.name),
                project_id: Some(row.project.id),
                labels: row.labels,
                generation: definition.generation,
                resource_version: stored.version.0.to_string(),
                managed_by: row.manager,
                created_at: row.created_at,
                owner: OwnerInfo::of(&row.chain),
                partial: false,
            },
            spec: shown.spec.into_inner(),
            status,
        })
    }

    fn definition_conditions(&self, row: &VmRow) -> Result<Vec<Condition>, Problem> {
        let mut conditions: Vec<_> = row.failure.iter().cloned().collect();
        let lacking = self.cannot_run(&row.definition);
        if !lacking.0.is_empty() {
            conditions.push(failed_condition(
                "unsupported",
                format!("this host cannot start the VM any more: {lacking}"),
                self.platform.since,
            ));
        }
        conditions.extend(self.over_limit_now(row)?);
        let roster = self.deps.late.fleet()?.roster();
        if let Err(error) = roster.policy().find(PolicyKind::Project, &row.project) {
            let later = roster.policy().projects.get(&row.project.name);
            conditions.push(failed_condition(
                "project",
                format!("{error}, so rights on the project do not count for this VM"),
                later.map_or(row.created_at, |later| later.created_at),
            ));
        }
        Ok(conditions)
    }

    fn runtime_conditions(
        &self,
        row: &VmRow,
        running: Option<&UnitState>,
        active: Option<&RunningAs>,
        conditions: &mut Vec<Condition>,
    ) {
        let definition = &row.definition;
        if let Some(unit) = running
            && row.spec().run_strategy() == RunStrategy::RerunOnFailure
            && let Err(problem) = self.check_cap(unit, definition, Cap::GuestPanicEvent)
        {
            conditions.push(failed_condition(
                "rerunOnFailure",
                problem.detail,
                row.created_at,
            ));
        }
        if row.spec().cpu_weight() != USUAL_CPU_WEIGHT
            && let Ok(offer) = self.platform.offer_for(definition)
            && let Err(message) = offer.has(Cap::CpuWeight)
        {
            conditions.push(failed_condition("cpuWeight", message, self.platform.since));
        }
        let spec = active.map_or(row.spec(), |running| &running.spec);
        if !spec.nics().is_empty()
            && let Some(unit) = running
            && unit.vmm == ActiveState::Active
            && unit.net == ActiveState::Failed
        {
            conditions.push(failed_condition(
                "networkReady",
                "the program that is the network of the VM ended, and its log on the node says \
                 why; the guest reaches nothing, and nothing reaches it, until the VM stops \
                 and starts",
                self.deps.clock.now(),
            ));
        }
    }

    fn phase(
        &self,
        row: &VmRow,
        unit: Option<&UnitState>,
        conditions: &mut Vec<Condition>,
    ) -> VmPhase {
        match unit.map_or(ActiveState::Inactive, |unit| unit.vmm) {
            ActiveState::Activating => VmPhase::Starting,
            ActiveState::Active => {
                let incarnation = unit.and_then(|unit| unit.incarnation);
                if self.heard(row.id).is_some_and(|link| {
                    (link.waiting_for_observation || link.lost) && Some(link.run) == incarnation
                }) {
                    VmPhase::Unknown
                } else if let Some(why) = incarnation.and_then(|run| self.pause(row, run)) {
                    conditions.extend(why);
                    VmPhase::Paused
                } else {
                    VmPhase::Running
                }
            }
            ActiveState::Deactivating => VmPhase::Stopping,
            // A guest that did not stop in time was stopped nevertheless.
            ActiveState::Failed if row.desired_power == DesiredPower::Stopped => VmPhase::Stopped,
            ActiveState::Failed => VmPhase::Failed,
            ActiveState::Inactive => {
                let makes = |reason: &str| {
                    [OpKind::Create, OpKind::Clone, OpKind::Restore]
                        .map(OpKind::key)
                        .contains(&reason)
                };
                let is_new = row.definition.launch.0 == 1 && row.last_stop.is_none();
                if is_new && row.lock.as_ref().is_some_and(|lock| makes(&lock.reason)) {
                    VmPhase::Pending
                } else {
                    VmPhase::Stopped
                }
            }
        }
    }

    fn restarts_in(
        &self,
        row: &VmRow,
        running: Option<&UnitState>,
        last_stop: Option<&StopRecord>,
    ) -> Option<Millis> {
        let ended_well = last_stop.is_some_and(|stop| stop.reason == StopReason::Guest);
        if running.is_some()
            || row.lock.is_some()
            || row.desired_power != DesiredPower::Running
            || row.is_over(self.deps.clock.now())
            || !starts_again(row.spec().run_strategy(), ended_well)
        {
            return None;
        }
        let now = self.deps.clock.monotonic();
        self.state().watches.get(&row.id)?.restarts_in(now)
    }

    // The running VMM can be older than the one that this node would start now.
    fn add_unsupported_changes(
        &self,
        unit: &UnitState,
        started: &RunningAs,
        definition: &Definition,
        changes: &mut Vec<String>,
    ) {
        let had = needs(&started.spec, &started.disks).caps;
        let asked = definition.needs().caps.into_iter().filter(|(cap, _)| {
            let is_new = !had.contains_key(cap) && !started.has.caps.contains(cap);
            is_new && self.check_cap(unit, definition, *cap).is_err()
        });
        for (_, field) in asked {
            let is_in = |known: &String| {
                let rest = field.strip_prefix(known.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            };
            if !changes.iter().any(is_in) {
                changes.push(field);
            }
        }
    }

    /// The wishes of the VM that were not granted when it was made. If it still runs as `earlier`,
    /// its guest has only what that says.
    fn missing(
        &self,
        definition: &Definition,
        earlier: Option<&RunningAs>,
    ) -> Vec<MissingCapability> {
        let earlier = earlier.map(|earlier| (&earlier.spec, &earlier.has));
        let (spec, has) = earlier.unwrap_or((&definition.spec, &definition.has));
        let mut needs = spec.needs();
        needs.keep(&has.caps);
        let selected = self.platform.offer_for(definition);
        let why = |cap| {
            let offer = match &selected {
                Ok(offer) => offer,
                Err(missing) => return missing.to_string(),
            };
            let lack = offer.lacks_for(cap, &has.caps);
            if lack.is_none() && definition.has.caps.contains(&cap) {
                return "the VM gets it when it restarts".to_owned();
            }
            lack.unwrap_or_else(|| {
                format!(
                    "the VM was made without it, and its hardware does not change by itself; add \
                     {cap} to placement.require.capabilities and restart the VM to give it one"
                )
            })
        };
        let missing = needs.wishes.into_keys().map(|cap| MissingCapability {
            capability: cap.to_string(),
            message: why(cap),
        });
        missing.collect()
    }

    /// How the last run of a VM that is down ended. `is_settled` says whether that will stay the
    /// answer to whether somebody `requested` it.
    async fn end_of(
        &self,
        row: &VmRow,
        requested: bool,
        is_settled: bool,
    ) -> Result<Option<End>, Problem> {
        let end = self.work_out_end(row, requested, is_settled).await?;
        if end.as_ref().map(|end| &end.stop) == row.last_stop.as_ref() {
            return Ok(end);
        }
        // Once the end is written down, what the proxy said about it is forgotten. That may have
        // happened since `row` was read.
        let now = self.row(row.id).await.map(|now| now.record.last_stop);
        let now = now.ok().filter(|now| *now != row.last_stop);
        Ok(now.map_or(end, |now| now.map(End::from)))
    }

    async fn work_out_end(
        &self,
        row: &VmRow,
        requested: bool,
        is_settled: bool,
    ) -> Result<Option<End>, Problem> {
        let known = row.last_stop.as_ref();
        let not_told = |reason, detail: String| {
            let unseen = |run: &Incarnation| known.is_none_or(|known| known.incarnation != *run);
            row.last_run.filter(unseen).map(|incarnation| StopRecord {
                reason,
                detail,
                incarnation,
                at: self.deps.clock.now(),
            })
        };
        let request = CoreRequest::ExitRecord { vm: row.id };
        let exit = match self.deps.host.call(request.into()).await {
            Ok(HostReply::Exit(Some(exit))) => Ok(exit),
            // The host forgets how its VMs ended when it boots.
            Ok(HostReply::Exit(None)) => Err(not_told(
                StopReason::HostShutdown,
                "the host went down".into(),
            )),
            Ok(_) => return Err(unexpected()),
            // It stays damaged, and the VM must not stay down for that.
            Err(refusal) if refusal.kind == RefusalKind::Invalid => {
                Err(not_told(StopReason::Unknown, refusal.message))
            }
            Err(refusal) => return Err(host_problem(refusal)),
        };
        let exit = match exit {
            Ok(exit) => exit,
            Err(stop) => return Ok(stop.or_else(|| row.last_stop.clone()).map(End::from)),
        };
        if let Some(known) = known.filter(|known| known.incarnation == exit.incarnation) {
            return Ok(Some(known.clone().into()));
        }
        let is_idle = row.idled == Some(exit.incarnation);
        let requested = requested || is_idle || self.has_stopped(row.id, exit.incarnation);
        let cause = self.cause(row.id, &exit);
        let (reason, detail) = explain(&cause, exit.stop, requested);
        let mut stop = StopRecord {
            reason,
            detail,
            incarnation: exit.incarnation,
            at: exit.at,
        };
        let was_asked = matches!(stop.reason, StopReason::Requested | StopReason::Forced);
        if was_asked && row.is_over(exit.at) {
            stop.reason = StopReason::Expired;
            stop.detail = "its time was up".into();
        } else if is_idle && stop.reason == StopReason::Requested {
            stop.reason = StopReason::Idle;
            stop.detail = "nobody used the VM, so it was asked to stop, and did".into();
        } else if exit.stop.is_some() && !requested && is_settled && self.was_there(exit.at) {
            stop.detail += "; roostd did not ask for that, somebody else stopped its unit";
        }
        let is_asked = stop.reason == StopReason::Idle;
        let by_guest = (is_asked || stop.reason == StopReason::Guest)
            && exit.stop.is_none()
            && self.guest_went_down(row.id, exit.incarnation, &cause, is_asked);
        Ok(Some(End { stop, by_guest }))
    }

    /// Writes down why a VM is down for the operation that holds its lock, so nobody starts the VM
    /// meanwhile. Its labels can change, and the operation has no next look at the VM.
    pub async fn settle_stop(self: &Arc<Self>, vm: VmId, requested: bool) -> Result<(), Problem> {
        loop {
            let seen = self.row(vm).await?;
            if self.note_stop(&seen, requested).await?.is_written {
                return Ok(());
            }
        }
    }

    /// Writes down why a VM is down, because the host forgets it at the next start. Lets go of the
    /// VM's proxy after that. Nothing is written if the VM changed since it was `seen` to be down: it
    /// may run again.
    pub async fn note_stop(
        self: &Arc<Self>,
        seen: &Versioned<VmRow>,
        requested: bool,
    ) -> Result<NotedStop, Problem> {
        let (vm, version, row) = (seen.record.id, seen.version, &seen.record);
        self.hear_out(vm).await;
        let end = self.end_of(row, requested, true).await?;
        let by_guest = end.as_ref().is_some_and(|end| end.by_guest);
        let stop = end.map(|end| end.stop);
        let last_run = row.last_run;
        let heard = self.heard(vm);
        if stop != row.last_stop || row.running.is_some() {
            let (now, last_stop, node) = (self.deps.clock.now(), stop.clone(), self.clone());
            let write = self.deps.store.write(move |tx| {
                let stored = tx.get::<VmRow>(&vm.to_string())?;
                let Some(stored) = stored.filter(|stored| stored.version == version) else {
                    return Ok(false);
                };
                tx.use_reserve();
                let mut row = stored.record;
                row.running = None;
                // A run that began and ended while nobody looked is news as well.
                let run = last_stop.as_ref().map(|stop| stop.incarnation);
                if let Some(run) = run {
                    row.follow_past(run);
                    // It took its time, and did stop.
                    let is_late = |failure: &Condition| failure.kind == OpKind::Stop.key();
                    if row.idled == Some(run) && row.failure.as_ref().is_some_and(is_late) {
                        row.failure = None;
                    }
                }
                if let (Some(heard), Some(stop)) = (heard, &last_stop)
                    && heard.run == stop.incarnation
                {
                    row.learn_of_agent(&heard);
                    row.learn_of_silence(&heard, stop.at);
                }
                row.last_stop = last_stop;
                tx.put(&row, Expect::Version(version))?;
                if let Some(stop) = &row.last_stop {
                    let message = format!("stopped ({}): {}", stop.reason, stop.detail);
                    tx.append_event(event(&row, now, EventAction::Status, &message))?;
                    // Any other operation has plans for the VM.
                    let is_free = row.lock.as_ref().is_none_or(|lock| lock.reason == IDLE);
                    if by_guest && is_free && node.may_go(vm, stop) {
                        node.end_was_wanted(tx, vm, stop.incarnation)?;
                    }
                }
                node.hold_as_in(tx, &row);
                Ok(true)
            });
            if !write.await? {
                // The next look at the VM finds the same, as long as the link is there.
                return Ok(NotedStop {
                    stop,
                    is_written: false,
                });
            }
        }
        if let Some(run) = last_run {
            self.unlink(vm, run);
        }
        Ok(NotedStop {
            stop,
            is_written: true,
        })
    }

    fn has_stopped(&self, vm: VmId, run: Incarnation) -> bool {
        let state = self.state();
        let watch = state.watches.get(&vm);
        watch.is_some_and(|watch| watch.stopping == Some(run))
    }

    /// Whether roostd would know of a request to stop a VM at that time. If it was down, that can
    /// have been `roostd user down --stop-vms`. If it is told to end, the host may be going down.
    fn was_there(&self, at: UnixMillis) -> bool {
        self.since <= at && !self.deps.late.is_leaving()
    }
}
