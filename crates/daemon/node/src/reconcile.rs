//! Makes the VMs follow their records without anybody asking.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use roost_api::{
    AuditRecord, CapacityOverride, DesiredPower, EventAction, OpKind, PeerKind, PortRange, Problem,
    ProblemCode, StopReason, Verdict,
};
use roost_auth::{Permit, SystemTask};
use roost_node_core::{
    Backoff, DesiredVm, Ledger, ReconcileAction, Run, StoppedCounter, plan_reconcile, rearm,
};
use roost_ops::host_problem;
use roost_privd_proto::{CoreRequest, HostReply, HostResult, RefusalKind, UnitState};
use roost_service::{DeleteOptions, PowerOptions, PowerVerb, WriteOptions};
use roost_spec::RunStrategy;
use roost_store::{Expect, Tx, Version, Versioned};
use roost_types::{
    Autostart, Incarnation, MiB, Millis, OnExpire, Overcommit, SHUTDOWN_SECONDS, UnixMillis, VmId,
};

use crate::{
    Node, State,
    operations::{event, failure},
    platform::is_up,
    records::VmRow,
    stopped::VmActivity,
    usage::{IDLE, Usage},
};

/// How long a VM that ended by itself goes unnoticed at most.
const EVERY: Duration = Duration::from_secs(2);
/// For a limit that the host refused, because it writes each request to its journal.
const ASK_AGAIN: Millis = Millis(10_000);
/// For one below what the VMs use, which can last for days.
const ASK_BUSY_AGAIN: Millis = Millis(60_000);

/// What the node remembers of a VM between two looks at it. All of it can start afresh.
#[derive(Default)]
pub struct Watch {
    backoff: Backoff,
    up_since: Option<Millis>,
    restart_at: Millis,
    /// The last run that roostd told the host to stop. It may end after the operation that did so.
    pub stopping: Option<Incarnation>,
    /// An end of life, and when that is on the monotonic clock. Worked out once, so that nobody
    /// moves it by setting the clock.
    reap: Option<(UnixMillis, Millis)>,
    /// After a stop or a deletion that failed, the node tries no other one before this.
    end_again_at: Millis,
    /// Whether the host was last told to start the VM when it boots, and for which record.
    autostart: Option<(Version, bool)>,
    /// What the last look could not do. It is logged once, or it would fill the log.
    trouble: Option<Problem>,
    pub usage: Usage,
    pub stopped: StoppedCounter,
}

impl Watch {
    /// Goes on with what an earlier roostd has counted.
    pub fn resume(known: &VmActivity) -> Self {
        Self {
            stopped: known.counter(),
            ..Self::default()
        }
    }

    pub fn operation_ended(&mut self, kind: OpKind, failed: bool, now: Millis) {
        match kind {
            OpKind::Create | OpKind::Start | OpKind::Restart if !failed => {
                self.up_since = Some(now);
            }
            // Not an end that the VM came to by itself.
            OpKind::Stop if !failed => self.up_since = None,
            OpKind::Start | OpKind::Restart | OpKind::Create => {
                self.up_since = None;
                self.restart_at = now.saturating_add(self.backoff.next(Millis(0)));
            }
            OpKind::Delete | OpKind::Stop => {
                self.end_again_at = now.saturating_add(self.backoff.next(Millis(0)));
            }
            _ => {}
        }
    }

    /// When a VM that is down starts again, unless that is due already.
    pub fn restarts_in(&self, now: Millis) -> Option<Millis> {
        let left = self.restart_at.saturating_sub(now);
        (self.up_since.is_none() && left > Millis(0)).then_some(left)
    }

    fn is_up(&mut self, now: Millis) {
        self.up_since.get_or_insert(now);
    }

    fn is_down(&mut self, now: Millis) {
        if let Some(since) = self.up_since.take() {
            let ran_for = Millis(now.0.saturating_sub(since.0));
            self.restart_at = now.saturating_add(self.backoff.next(ran_for));
        }
    }

    fn ends_at(
        &mut self,
        row: &VmRow,
        wall: UnixMillis,
        now: Millis,
    ) -> Option<(Millis, OnExpire)> {
        let (end, ttl) = (row.expires_at()?, row.ttl()?);
        let known = self.reap.filter(|(known, _)| *known == end);
        let (_, at) = known.unwrap_or_else(|| (end, rearm(end, ttl, wall, now)));
        self.reap = Some((end, at));
        let (_, what) = row.spec().lifetime().end()?;
        Some((self.not_before_retry(at), what))
    }

    /// When the node next tries to end a VM for which that is `due`. It waits after a failure.
    pub fn not_before_retry(&self, due: Millis) -> Millis {
        due.max(self.end_again_at)
    }
}

#[derive(Clone)]
pub struct Told {
    request: CoreRequest,
    answer: HostResult,
    /// On the monotonic clock.
    again: Millis,
}

impl Node {
    /// Looks after the VMs for as long as the node exists.
    pub fn look_after(self: &Arc<Self>) {
        let node = Arc::downgrade(self);
        let changed = self.changed.clone();
        tokio::spawn(async move {
            // Operations need the other services, which exist a moment later than this one.
            while node
                .upgrade()
                .is_some_and(|node| node.deps.late.vms().is_err())
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let mut known = None;
            while let Some(node) = node.upgrade() {
                let problem = node.reconcile().await.err();
                // A problem that lasts would fill the log.
                if let Some(problem) = problem.as_ref().filter(|_| problem != known) {
                    tracing::warn!(%problem, "cannot look after the VMs");
                }
                known = problem;
                drop(node);
                // Either way it is time to look again.
                let _ = tokio::time::timeout(EVERY, changed.notified()).await;
            }
        });
    }

    async fn reconcile(self: &Arc<Self>) -> Result<(), Problem> {
        self.follow_settings().await;
        self.forget_lapsed();
        let before = {
            let state = self.state();
            let watches = state.watches.iter();
            watches.map(|(vm, watch)| (*vm, watch.stopped)).collect()
        };
        // The other way round, an operation that ends in between would look like a crash.
        let activities = self.activities().await?;
        let rows = self.rows().await?;
        let there = rows.iter().map(|stored| stored.record.id).collect();
        forget_gone(&mut self.state().watches, &before, &there);
        let units = self.units().await?;
        let mut desired = Vec::with_capacity(rows.len());
        for stored in &rows {
            let unit = units.iter().find(|unit| unit.vm == stored.record.id);
            let before = before.get(&stored.record.id).copied();
            let before = before.unwrap_or_default();
            let (vm, trouble) = self.look_at(stored, unit, before).await;
            desired.push(vm);
            self.report(stored.record.id, trouble);
        }
        let now = self.deps.clock.monotonic();
        for action in plan_reconcile(&desired, &units, now) {
            let done = match action {
                ReconcileAction::Adopt(vm) => {
                    if let Some(unit) = units.iter().find(|unit| unit.vm == vm) {
                        self.adopt(vm, unit);
                    }
                    Ok(())
                }
                ReconcileAction::Start(vm) => self.act(&rows, vm, SystemTask::Reconcile).await,
                ReconcileAction::Stop(vm) => self.act(&rows, vm, SystemTask::TtlStop).await,
                ReconcileAction::StopIdle(vm) => self.act(&rows, vm, SystemTask::IdleStop).await,
                ReconcileAction::Reap(vm) => self.act(&rows, vm, SystemTask::TtlReaper).await,
                ReconcileAction::ReapStopped(vm) => {
                    self.act(&rows, vm, SystemTask::StoppedReaper).await
                }
                ReconcileAction::ReportOrphan(vm) => {
                    self.report_orphan(vm);
                    Ok(())
                }
            };
            if let Err(problem) = done {
                tracing::warn!(?action, %problem, "cannot act on a VM");
            }
        }
        self.retry_full_disks(now);
        let noted = self.note_stopped(&rows, &activities).await;
        noted.and(self.release_grants().await)
    }

    /// What the owner of the node decided since the last look.
    async fn follow_settings(&self) {
        let Ok(fleet) = self.deps.late.fleet() else {
            return;
        };
        let settings = fleet.own_settings();
        self.follow_owner(&mut self.state().ledger);
        self.refresh_policies(settings.guest_api).await;
        let limit = settings
            .shutdown_timeout_seconds
            .unwrap_or(SHUTDOWN_SECONDS);
        let limit = Millis(u64::from(limit) * 1000);
        let request = CoreRequest::SetShutdownLimit { limit };
        self.limit_host("how long a shutdown of the host takes", request)
            .await;
        let budget = self.platform.memory_for_vms(&settings.capacity);
        let limit = self.memory_limit(&settings.capacity);
        let request = CoreRequest::SetMemoryLimit { limit };
        if self
            .limit_host("the memory of all VMs together", request)
            .await
            && limit.is_some()
        {
            self.platform
                .protected_memory
                .store(budget.0, Ordering::Relaxed);
        }
    }

    /// When VMs can want more memory than there is for them, one of them has to go, and not roost or
    /// whatever else runs on the host. If nothing was promised twice, no VM may lose what it was
    /// promised.
    fn memory_limit(&self, settings: &CapacityOverride) -> Option<MiB> {
        let for_vms = self.platform.memory_for_vms(settings);
        let (mut promised, mut with_vmms, mut largest) = (MiB(0), MiB(0), MiB(0));
        let now = self.deps.clock.monotonic();
        let state = self.state();
        // A reservation must either count towards this limit or wait for the host to accept it.
        // In particular the host may be about to remove the previous limit.
        self.platform.protected_memory.store(0, Ordering::Relaxed);
        for vm in state.ledger.promised(now) {
            // Such a VM is down and has to claim its memory again.
            if vm.memory == MiB(0) {
                continue;
            }
            let with_vmm = self.platform.memory_max(vm);
            promised = promised.saturating_add(vm.memory);
            with_vmms = with_vmms.saturating_add(with_vmm);
            largest = largest.max(with_vmm);
        }
        // The VMs from before a setting changed keep their memory, so the settings alone do not tell.
        if promised > for_vms {
            // With less than that, the largest one could not even run alone.
            return Some(for_vms.max(largest));
        }
        // This one has to be there already when somebody promises more: the host refuses a limit while
        // the VMs use more than that.
        let is_shared = (settings.memory_overcommit).is_some_and(|times| times > Overcommit::NONE);
        is_shared.then(|| for_vms.max(with_vmms))
    }

    /// Whoever compares something with the ledger does this first, so that a setting counts at once.
    pub fn follow_owner(&self, ledger: &mut Ledger) {
        if let Ok(fleet) = self.deps.late.fleet() {
            let settings = fleet.own_settings();
            ledger.set_capacity(self.platform.offered(&settings.capacity));
            let ports = settings.forward_ports.unwrap_or(PortRange::FORWARDS);
            ledger.set_dynamic(ports.first..=ports.last);
        }
    }

    /// The host keeps the limit, because it has to hold without roostd.
    async fn limit_host(&self, what: &'static str, request: CoreRequest) -> bool {
        let told = self.state().told.get(what).cloned();
        let earlier = told.filter(|told| told.request == request);
        let now = self.deps.clock.monotonic();
        if let Some(told) = &earlier
            && (told.answer.is_ok() || now < told.again)
        {
            return matches!(told.answer, Ok(HostReply::Done));
        }
        let answer = self.deps.host.call(request.clone().into()).await;
        // A problem that lasts would fill the log, and its text can have a number that changes.
        let kind = |answer: &HostResult| answer.as_ref().err().map(|refusal| refusal.kind);
        if let Err(refusal) = &answer
            && (refusal.kind != RefusalKind::Unsupported
                || matches!(request, CoreRequest::SetMemoryLimit { limit: Some(_) }))
            && earlier.and_then(|told| kind(&told.answer)) != Some(refusal.kind)
        {
            tracing::warn!(%refusal, "cannot limit {what}");
        }
        let wait = match kind(&answer) {
            // A roost-privd of another version says the same, until the update is over.
            Some(RefusalKind::Busy | RefusalKind::Unsupported) => ASK_BUSY_AGAIN,
            _ => ASK_AGAIN,
        };
        let applied = matches!(answer, Ok(HostReply::Done));
        let told = Told {
            request,
            answer,
            again: now.saturating_add(wait),
        };
        self.state().told.insert(what, told);
        applied
    }

    fn report(&self, vm: VmId, trouble: Option<Problem>) {
        let mut state = self.state();
        let watch = state.watches.entry(vm).or_default();
        if let Some(problem) = trouble.as_ref().filter(|_| trouble != watch.trouble) {
            tracing::warn!(%vm, %problem, "cannot look after a VM");
        }
        watch.trouble = trouble;
    }

    /// Writes down what happened to a VM since the last look, and says what it should be. Trouble
    /// with one VM must not keep the node from looking after the others. `before` is what the node
    /// had counted when it read `stored`.
    async fn look_at(
        self: &Arc<Self>,
        stored: &Versioned<VmRow>,
        unit: Option<&UnitState>,
        before: StoppedCounter,
    ) -> (DesiredVm, Option<Problem>) {
        let row = &stored.record;
        let up = unit.filter(|unit| is_up(unit));
        let mut last_stop = row.last_stop.clone();
        let told = self.tell_autostart(stored).await;
        let noted = match (&row.lock, up) {
            (Some(lock), _) if lock.reason == crate::depart::REASON => Ok(()),
            (Some(lock), _) => self.pick_up(lock.operation).await,
            (None, Some(unit)) if self.is_used_again(row, unit) => self.runs_on(stored).await,
            (None, Some(unit)) => self.note_run(stored, unit).await,
            (None, None) => {
                let requested = row.desired_power == DesiredPower::Stopped;
                let noted = self.note_stop(stored, requested).await;
                let given = self.give_back(stored).await;
                noted.map(|noted| last_stop = noted.stop).and(given)
            }
        };
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let adopted = self.is_adopted(row.id, up);
        let busy = row.lock.is_some();
        // While an idle stop asks the guest, it still matters whether somebody uses it.
        let is_changing = (row.lock.as_ref()).is_some_and(|lock| lock.reason != IDLE);
        let waits = row.spec().autostart().is_some() && row.starts_with_host().is_none();
        let strategy = if waits && up.is_none() && self.host_has_booted_since(row).await {
            RunStrategy::Always
        } else {
            row.spec().run_strategy()
        };
        let mut state = self.state();
        let State { watches, links, .. } = &mut *state;
        let watch = watches.entry(row.id).or_default();
        match (busy, up) {
            (true, _) => {}
            (_, Some(_)) => watch.is_up(now),
            (_, None) => watch.is_down(now),
        }
        let mut desired = DesiredVm {
            vm: row.id,
            // Without the reason why it is down, nobody knows whether it should be up again.
            should_run: row.desired_power == DesiredPower::Running && noted.is_ok(),
            strategy,
            ended_well: (last_stop.as_ref()).is_some_and(|stop| stop.reason == StopReason::Guest),
            restart_at: watch.restart_at,
            ends: watch.ends_at(row, wall, now),
            is_unused: false,
            is_left: false,
            adopted,
            busy,
        };
        let run = match up {
            Some(unit) => {
                let link = links.get(&row.id).filter(|link| link.is_of(unit));
                link.map_or(Run::Unheard, |link| link.guest(row.may_have_card(unit)))
            }
            None if desired.comes_back(now) => Run::Restarting,
            None => Run::Down,
        };
        watch.usage.look(run, is_changing, now, wall);
        watch.usage.report(row);
        // Under the same lock as the look, so that a stream that somebody opens now is seen either
        // here or when the stop begins.
        desired.is_unused = watch.usage.is_unused(row) && watch.end_again_at <= now;
        // Otherwise somebody has stopped or changed the VM since, and `row` knows nothing of that.
        if watch.stopped == before {
            let goes = row.spec().lifetime().keep_stopped().is_some();
            // Without the reason why it is down, nobody knows for how long to keep it.
            let is_down = run == Run::Down && !busy && noted.is_ok();
            let stopped = &mut watch.stopped;
            stopped.look(row.last_run, goes && is_down, now);
            let brief = row.kept_briefly();
            match up.filter(|unit| unit.incarnation == row.last_run) {
                Some(_) => stopped.expect(row.last_run, brief),
                // Whoever ended a run that is over may not have heard of this.
                None => stopped.lasts(brief),
            }
            let kept_for = row.kept_for(stopped);
            let is_over = kept_for.is_some_and(|time| stopped.stopped() >= time);
            desired.is_left = is_down && is_over && watch.end_again_at <= now;
        }
        (desired, noted.and(told).err())
    }

    /// When the host boots, it starts VMs without asking roostd. An operation may have told it
    /// something else than what holds after it.
    async fn tell_autostart(&self, stored: &Versioned<VmRow>) -> Result<(), Problem> {
        let row = &stored.record;
        let told = (self.state().watches.get(&row.id)).and_then(|watch| watch.autostart);
        let holds = told.is_some_and(|(of, starts)| {
            of == stored.version || (!starts && row.spec().autostart().is_none())
        });
        if row.lock.is_some() || holds {
            return Ok(());
        }
        let to = row.starts_with_host();
        self.set_autostart(row, to).await?;
        // The record may have changed meanwhile, and then the next look tells the host again.
        let mut state = self.state();
        state.watches.entry(row.id).or_default().autostart = Some((stored.version, to.is_some()));
        Ok(())
    }

    async fn set_autostart(&self, row: &VmRow, to: Option<Autostart>) -> Result<(), Problem> {
        let (vm, autostart) = (row.id, to);
        // Whether a call that fails had an effect is not known.
        self.state().watches.entry(vm).or_default().autostart = None;
        let set = CoreRequest::SetAutostart { vm, autostart };
        match self.deps.host.call(set.into()).await {
            // The host does not have the VM, so it cannot start it.
            Err(refusal) if to.is_none() && refusal.kind == RefusalKind::Missing => Ok(()),
            answer => answer.map(drop).map_err(host_problem),
        }
    }

    /// Before others may have the memory of a VM, or a host that boots right then starts it all the same.
    pub async fn forget_autostart(&self, row: &VmRow) -> Result<(), Problem> {
        match row.starts_with_host() {
            Some(_) => self.set_autostart(row, None).await,
            None => Ok(()),
        }
    }

    /// Whether the host went down after the last run of a VM. It forgets then how that ended.
    async fn host_has_booted_since(&self, row: &VmRow) -> bool {
        let request = CoreRequest::ExitRecord { vm: row.id };
        let record = self.deps.host.call(request.into()).await;
        row.last_run.is_some() && matches!(record, Ok(HostReply::Exit(None)))
    }

    /// A VM that is down after its time is over cannot start, and one that nobody used may stay down for
    /// days, so others may have its CPUs and memory.
    async fn give_back(self: &Arc<Self>, stored: &Versioned<VmRow>) -> Result<(), Problem> {
        let mut row = stored.record.clone();
        if row.must_claim || !row.leaves_room(self.deps.clock.now()) {
            return Ok(());
        }
        self.forget_autostart(&row).await?;
        row.must_claim = true;
        // Whoever started it since the look at the host changed its record. So did this look, if it
        // wrote down why the VM ended.
        self.store_if_unchanged(row, stored.version).await?;
        // Either way the rest is up to the next look.
        self.changed.notify_one();
        Ok(())
    }

    async fn note_run(
        self: &Arc<Self>,
        stored: &Versioned<VmRow>,
        unit: &UnitState,
    ) -> Result<(), Problem> {
        let mut row = stored.record.clone();
        row.follow(Some(unit));
        let heard = self.heard(row.id);
        if let Some(heard) = heard.filter(|heard| Some(heard.run) == unit.incarnation) {
            row.learn_of_agent(&heard);
        }
        let notes = |row: &VmRow| {
            let of_agent = (row.had_agent, row.agent_user.clone());
            (row.last_run, row.must_claim, of_agent)
        };
        let old = &stored.record;
        let runs_the_same = row.running == old.running && row.ran == old.ran;
        if notes(&row) == notes(old) && runs_the_same {
            return Ok(());
        }
        self.store_if_unchanged(row, stored.version).await
    }

    /// Somebody else's change is news as well, and the next look sees both.
    async fn store_if_unchanged(
        self: &Arc<Self>,
        row: VmRow,
        version: Version,
    ) -> Result<(), Problem> {
        let node = self.clone();
        let write = self.deps.store.write(move |tx: &mut Tx<'_>| {
            let current = tx.get::<VmRow>(&row.id.to_string())?;
            if current.is_some_and(|current| current.version == version) {
                tx.put(&row, Expect::Version(version))?;
                node.hold_as_in(tx, &row);
            }
            Ok(())
        });
        Ok(write.await?)
    }

    /// Does what the node may do on its own. If that is refused, the node takes its time before it
    /// tries again, and the VM says why.
    async fn act(
        self: &Arc<Self>,
        rows: &[Versioned<VmRow>],
        vm: VmId,
        task: SystemTask,
    ) -> Result<(), Problem> {
        let seen = rows.iter().find(|row| row.record.id == vm);
        let current = self.row(vm).await;
        let Some(row) = seen.filter(|seen| current.is_ok_and(|now| now.version == seen.version))
        else {
            // Somebody changed the VM, perhaps so that this is not wanted any more.
            return Ok(());
        };
        let Err(problem) = self.try_to_act(row, task).await else {
            return Ok(());
        };
        if matches!(
            problem.code,
            ProblemCode::PreconditionFailed | ProblemCode::Locked
        ) {
            return Ok(());
        }
        let now = self.deps.clock.monotonic();
        let kind = match task {
            SystemTask::TtlReaper | SystemTask::StoppedReaper => OpKind::Delete,
            SystemTask::TtlStop | SystemTask::IdleStop => OpKind::Stop,
            SystemTask::Reconcile | SystemTask::Autostart => OpKind::Start,
        };
        {
            let mut state = self.state();
            let watch = state.watches.entry(vm).or_default();
            watch.operation_ended(kind, true, now);
        }
        self.note_failure(vm, kind, &problem).await?;
        Err(problem)
    }

    async fn note_failure(&self, vm: VmId, kind: OpKind, problem: &Problem) -> Result<(), Problem> {
        let failure = failure(kind, problem, self.deps.clock.now());
        let write = self.deps.store.write(move |tx: &mut Tx<'_>| {
            let Some(stored) = tx.get::<VmRow>(&vm.to_string())? else {
                return Ok(());
            };
            let mut row = stored.record;
            let known = row.failure.as_ref().map(|known| &known.message);
            if row.lock.is_some() || known == Some(&failure.message) {
                return Ok(());
            }
            let message = format!("{kind} failed: {}", failure.message);
            let news = event(&row, failure.since, EventAction::Status, &message);
            row.failure = Some(failure);
            tx.put(&row, Expect::Version(stored.version))?;
            tx.append_event(news)?;
            Ok(())
        });
        Ok(write.await?)
    }

    /// Leaves a trace of it first.
    async fn try_to_act(
        self: &Arc<Self>,
        row: &Versioned<VmRow>,
        task: SystemTask,
    ) -> Result<(), Problem> {
        let target = row.record.target(self.deps.node.id, None);
        let permit = Permit::system(&self.authority, task, target);
        let record = AuditRecord {
            at: self.deps.clock.now(),
            node: self.deps.node.id,
            request_id: format!("system-{:016x}", rand::random::<u64>()),
            principal: None,
            op: permit.op().to_owned(),
            target: permit.target().own.to_string(),
            verdict: Verdict::Allow {
                reason: permit.reason().clone(),
            },
            peer: PeerKind::System,
            proof: None,
            count: 1,
        };
        self.deps.late.access()?.audit(record).await?;
        let verb = match task {
            SystemTask::TtlReaper | SystemTask::StoppedReaper => {
                let options = DeleteOptions {
                    write: WriteOptions {
                        force: true,
                        if_match: Some(row.version.0.to_string()),
                        ..WriteOptions::default()
                    },
                    ..DeleteOptions::default()
                };
                return self.delete(&permit, options).await.map(drop);
            }
            SystemTask::IdleStop => return self.stop_unused(&permit, row.version).await,
            SystemTask::TtlStop => PowerVerb::Stop,
            SystemTask::Reconcile | SystemTask::Autostart => PowerVerb::Start,
        };
        let options = PowerOptions::default();
        let begun = self.power(&permit, verb, options, Some(row.version));
        begun.await.map(drop)
    }

    fn report_orphan(&self, vm: VmId) {
        if self.state().orphans.insert(vm) {
            tracing::warn!(%vm, "a VM runs here that has no record; it is left alone");
        }
    }

    /// Gives back what was reserved for creates that nobody committed.
    pub fn forget_lapsed(&self) {
        let now = self.deps.clock.monotonic();
        let mut state = self.state();
        let State {
            ledger, pending, ..
        } = &mut *state;
        // The ledger drops lapsed reservations also when somebody else asks it for something.
        ledger.expire(now);
        pending.retain(|vm, _| ledger.state(vm).is_some());
    }
}

/// Whoever used a VM just when it went away left a memory of it behind. `there` are the VMs of a
/// moment after that of `watched`, or this would forget one that is new.
fn forget_gone(
    watches: &mut BTreeMap<VmId, Watch>,
    watched: &BTreeMap<VmId, StoppedCounter>,
    there: &BTreeSet<VmId>,
) {
    watches.retain(|vm, _| there.contains(vm) || !watched.contains_key(vm));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_remembers_nothing_of_a_vm_that_is_gone() {
        let [stays, gone, new] = [1, 2, 3].map(|n| VmId::new(UnixMillis(n), [0; 10]));
        let mut watches: BTreeMap<_, _> =
            [stays, gone, new].map(|vm| (vm, Watch::default())).into();
        let watched = [stays, gone].map(|vm| (vm, StoppedCounter::default()));
        forget_gone(&mut watches, &watched.into(), &[stays].into());
        assert_eq!(watches.into_keys().collect::<Vec<_>>(), [stays, new]);
    }
}
