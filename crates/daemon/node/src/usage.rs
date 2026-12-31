//! For how long nobody has used each VM, what tells that somebody does, and what becomes of a VM that
//! nobody uses.

use std::sync::Arc;

use roost_api::{
    DesiredPower, EventAction, LastUse, OpKind, Problem, ProblemCode, StopReason, StopRecord,
    VmIdle, ops,
};
use roost_auth::Permit;
use roost_node_core::{Blind, IdleCounter, Run, Sight, Since};
use roost_ops::VmOp;
use roost_privd_proto::UnitState;
use roost_service::{About, InUse, Users};
use roost_spec::built_in;
use roost_store::{Expect, StoreError, Version, Versioned};
use roost_types::{Incarnation, Millis, UnixMillis, VmId, VmUse, time_text};

use crate::{
    Node, State,
    definition::graceful,
    operations::{Change, event},
    records::VmRow,
};

/// Why an operation holds a VM that nobody uses.
pub const IDLE: &str = "idle";

/// What the node remembers of the use of a VM. Nobody saw what happened before, so it starts afresh
/// with roostd.
#[derive(Default)]
pub struct Usage {
    idle: IdleCounter,
    /// Those who have a stream into the guest open.
    streams: Users,
    /// What the guest itself got from roost under a grant and still has open.
    grants: Users,
    /// The log says already that nobody uses the VM.
    is_told: bool,
    /// The run whose guest was asked to shut down and did not say no.
    asked: Option<Incarnation>,
}

impl Usage {
    /// Somebody has something open right now, whatever the last look saw.
    pub fn open(&self) -> Option<VmUse> {
        if self.streams.is_any() {
            Some(VmUse::Stream)
        } else if self.grants.is_any() {
            Some(VmUse::Grant)
        } else {
            None
        }
    }

    /// Whether the node knows that nobody has used the VM for so long.
    pub fn is_idle_for(&self, timeout: Millis) -> bool {
        let sees_it = self.idle.blind().is_none();
        sees_it && self.open().is_none() && self.idle.unused() >= timeout
    }

    /// The same for as long as the spec of an ephemeral VM says.
    pub fn is_unused(&self, row: &VmRow) -> bool {
        timeout(row).is_some_and(|timeout| self.is_idle_for(timeout))
    }

    /// When that will be so if nobody uses the VM before.
    fn is_unused_at(&self, row: &VmRow) -> Option<Millis> {
        let timeout = timeout(row).filter(|_| self.open().is_none());
        self.idle.reaches(timeout?)
    }

    pub fn used(&mut self, by: VmUse, now: Millis, wall: UnixMillis) {
        self.idle.used(by, now, wall);
    }

    fn opened(&mut self, by: VmUse, now: Millis, wall: UnixMillis) -> InUse {
        self.used(by, now, wall);
        let users = match by {
            VmUse::Grant => &self.grants,
            _ => &self.streams,
        };
        users.one_more()
    }

    fn is_asked(&mut self, run: Incarnation) {
        self.asked = Some(run);
        self.idle.asked();
    }

    /// The guest still runs after an idle stop that failed for this reason.
    pub fn runs_on(&mut self, why: ProblemCode, now: Millis) {
        if why == ProblemCode::Timeout {
            // It may still go down for that.
            self.idle.count_again(now);
            return;
        }
        self.asked = None;
        if why == ProblemCode::PreconditionFailed {
            // Perhaps because somebody has logged in since its last report.
            self.start_over(now);
        }
    }

    /// Somebody may have used the VM while the node could not hear of it.
    pub fn start_over(&mut self, now: Millis) {
        self.idle.start_over(now);
    }

    pub fn look(&mut self, run: Run, is_changing: bool, now: Millis, wall: UnixMillis) {
        let sight = Sight {
            open: self.open(),
            is_changing,
            run,
        };
        self.idle.look(&sight, now, wall);
    }

    /// What people see of it.
    fn shown(&self, stop_at: Option<UnixMillis>) -> Option<VmIdle> {
        let blind = self.idle.blind();
        // Nobody can use it, and nothing would come of that.
        (blind != Some(Blind::Down)).then(|| VmIdle {
            unused_seconds: self.idle.unused().0 / 1_000,
            last_use: self.idle.last_use().map(|(by, at)| LastUse { by, at }),
            stands_still: blind.map(|why| why.to_string()),
            stop_at,
        })
    }

    /// Whether this is the first time since the last use.
    fn is_news(&mut self, timeout: Millis) -> bool {
        self.is_told &= self.idle.unused() >= timeout;
        self.is_idle_for(timeout) && !std::mem::replace(&mut self.is_told, true)
    }

    /// Says once in the log that nobody uses the VM.
    pub fn report(&mut self, row: &VmRow) {
        let own = row.spec().lifetime().idle();
        let timeout = own.unwrap_or(built_in::IDLE_TIMEOUT_SECONDS);
        if self.is_news(Millis(timeout.saturating_mul(1_000))) {
            let (vm, name) = (row.id, &row.name);
            let last_use = self.idle.last_use().map(|(by, _)| by.key());
            tracing::info!(%vm, %name, last_use, "nobody has used the VM for {}", time_text(timeout));
        }
    }
}

/// For how long nobody may use the VM until it is stopped for that.
fn timeout(row: &VmRow) -> Option<Millis> {
    let seconds = row.spec().lifetime().idle()?;
    Some(Millis(seconds.saturating_mul(1_000)))
}

/// Somebody uses a VM after all, or nobody can tell any more.
pub fn in_use() -> Problem {
    let detail = "somebody uses the VM by now, or roost cannot see whether anybody does";
    Problem::new(ProblemCode::PreconditionFailed, detail)
}

impl State {
    /// `None` unless the node knows that nobody has used this run of the VM for as long as its spec
    /// says.
    fn unused(&mut self, row: &VmRow, run: Incarnation) -> Option<&mut Usage> {
        let link = self.links.get(&row.id);
        let usage = &mut self.watches.get_mut(&row.id)?.usage;
        (link?.is_of_run(run) && usage.is_unused(row)).then_some(usage)
    }
}

impl Node {
    /// Whether the guest may be asked to shut down right now. If somebody uses the VM after that and it
    /// still runs, it goes on like any other.
    pub fn may_ask(&self, row: &VmRow, run: Incarnation) -> bool {
        let mut state = self.state();
        let usage = state.unused(row, run);
        usage.map(|usage| usage.is_asked(run)).is_some()
    }

    /// The guest of a VM that nobody uses is asked to shut down. If the VM waits for its restart, it
    /// stays down. `seen` is the version that this was decided for.
    pub async fn stop_unused(
        self: &Arc<Self>,
        permit: &Permit,
        seen: Version,
    ) -> Result<(), Problem> {
        permit.require(ops::VM_STOP.spec.id)?;
        let vm = permit.vm_id()?;
        if self.unit(vm).await?.is_none() {
            return self.leave_down(vm, seen).await;
        }
        let node = self.clone();
        let change = move |row: &mut VmRow| {
            // A stream counts itself before it looks for the lock that this takes, so one of the two
            // sees the other.
            let run = row.last_run;
            let run = run.filter(|run| node.state().unused(row, *run).is_some());
            let run = run.ok_or_else(in_use)?;
            let again = row.idled.replace(run) == Some(run);
            let known = node.activity(vm).filter(|known| known.run == Some(run));
            Ok(Change {
                is_own: true,
                ..Change::from(VmOp::StopIdle {
                    vm,
                    run,
                    graceful: row.patience(graceful(row.spec()), node.deps.clock.now()),
                    before: std::mem::replace(&mut row.desired_power, DesiredPower::Stopped),
                    again,
                    is_to_go_on: known.is_some_and(|known| known.is_to_go_on),
                })
            })
        };
        self.begin(vm, Some(seen), change).await.map(drop)
    }

    /// There is no guest to ask and nothing to wait for, so no operation holds the VM.
    async fn leave_down(self: &Arc<Self>, vm: VmId, seen: Version) -> Result<(), Problem> {
        let mut row = self.row(vm).await?.record;
        self.forget_autostart(&row).await?;
        let (node, now) = (self.clone(), self.deps.clock.now());
        let write = self.deps.store.write(move |tx| {
            // Whoever has tried to use the VM since then waits for it.
            let watch = |state: &State| Some(state.watches.get(&vm)?.usage.is_unused(&row));
            if watch(&node.state()) != Some(true) {
                return Err(StoreError::Stale);
            }
            (row.desired_power, row.idled) = (DesiredPower::Stopped, row.last_run);
            // Here, because one that has never run looks like any new VM after this.
            row.must_claim = true;
            tx.put(&row, Expect::Version(seen))?;
            node.is_wanted(tx, vm)?;
            node.hold_as_in(tx, &row);
            let message = "stays down, because nobody uses it";
            tx.append_event(event(&row, now, EventAction::Status, message))
        });
        Ok(write.await.map(drop)?)
    }

    /// Whether a guest that ended its run did what somebody wanted. If an idle stop asked it to, the node
    /// has to know that nobody has used the VM since: whoever did would lose it. The VM may run like any
    /// other by then, and its guest go down for that all the same.
    pub fn may_go(&self, vm: VmId, stop: &StopRecord) -> bool {
        let state = self.state();
        let usage = state.watches.get(&vm).map(|watch| &watch.usage);
        match usage.filter(|usage| usage.asked == Some(stop.incarnation)) {
            Some(usage) => usage.idle.since_asked() == Since::Unused,
            None => stop.reason != StopReason::Idle,
        }
    }

    /// Whether somebody uses a run whose guest was asked to shut down and did not.
    pub fn is_used_again(&self, row: &VmRow, unit: &UnitState) -> bool {
        let state = self.state();
        let watch = state.watches.get(&row.id);
        let was_asked = row.idled.is_some() && row.idled == unit.incarnation;
        was_asked && watch.is_some_and(|watch| watch.usage.idle.since_asked() == Since::Used)
    }

    /// Whoever uses the VM now would lose it for good if it stayed one that is to be stopped, because
    /// nothing would start it again after a crash.
    pub async fn runs_on(self: &Arc<Self>, seen: &Versioned<VmRow>) -> Result<(), Problem> {
        let (mut row, version) = (seen.record.clone(), seen.version);
        (row.desired_power, row.idled) = (DesiredPower::Running, None);
        // What was wrong is that it did not stop.
        row.failure = (row.failure).filter(|failure| failure.kind != OpKind::Stop.key());
        let (now, node) = (self.deps.clock.now(), self.clone());
        let write = self.deps.store.write(move |tx| {
            tx.put(&row, Expect::Version(version))?;
            // Its guest may still go down for what it was asked, and only this says so then.
            node.goes_on(tx, &row)?;
            let message = "runs on, because somebody uses it again";
            tx.append_event(event(&row, now, EventAction::Status, message))
        });
        match write.await {
            // Somebody else's change is news as well, and the next look sees both.
            Err(StoreError::Stale) => Ok(()),
            written => Ok(written.map(drop)?),
        }
    }

    pub fn idle(&self, row: &VmRow) -> Option<VmIdle> {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let state = self.state();
        let watch = state.watches.get(&row.id)?;
        let unused_at = watch.usage.is_unused_at(row).filter(|_| row.lock.is_none());
        let stop_at = unused_at.map(|at| watch.not_before_retry(at));
        let stop_at = stop_at.map(|at| wall.after(at.saturating_sub(now)));
        watch.usage.shown(stop_at)
    }

    /// Somebody uses the VM now. What becomes of it does not matter: whoever tries wants the VM.
    pub fn saw_use(&self, vm: VmId, by: VmUse) {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let mut state = self.state();
        let watch = state.watches.entry(vm).or_default();
        watch.usage.used(by, now, wall);
        if by == VmUse::Change {
            watch.stopped.start_over();
        }
    }

    /// The VM is in use from now on until the result is gone, and whoever wants to stop it as an idle
    /// one sees that.
    pub fn opened(&self, vm: VmId, by: VmUse) -> InUse {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let mut state = self.state();
        let usage = &mut state.watches.entry(vm).or_default().usage;
        usage.opened(by, now, wall)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Millis = Millis(3_600_000);

    /// A VM that nobody has used for an hour, and the time when that is so.
    fn idle(usage: &mut Usage, mut now: Millis) -> Millis {
        for _ in 0..HOUR.0 / 2_000 {
            now = now.saturating_add(Millis(2_000));
            usage.look(Run::Restarting, false, now, UnixMillis(0));
        }
        now
    }

    #[test]
    fn it_is_news_once_that_nobody_uses_a_vm() {
        let mut usage = Usage::default();
        usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        let mut now = idle(&mut usage, Millis(0));
        assert!(usage.is_news(HOUR));
        assert!(!usage.is_news(HOUR));
        // For a moment the node cannot tell.
        usage.look(Run::Restarting, true, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        usage.look(Run::Restarting, false, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));

        usage.used(VmUse::Port, now, UnixMillis(0));
        assert!(!usage.is_news(HOUR));
        now = idle(&mut usage, now);
        assert!(usage.is_news(HOUR));
        assert!(!usage.is_news(HOUR));
        assert!(now > HOUR);
    }

    #[test]
    fn a_vm_is_idle_only_while_the_node_sees_it_and_nobody_has_anything_open() {
        let mut usage = Usage::default();
        usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
        let now = idle(&mut usage, Millis(0));
        assert!(usage.is_idle_for(HOUR));
        assert!(!usage.is_idle_for(Millis(HOUR.0 + 1)));
        // At once, and not from the next look on.
        let stream = usage.streams.one_more();
        assert_eq!(usage.open(), Some(VmUse::Stream));
        assert!(!usage.is_idle_for(HOUR));
        drop(stream);
        assert!(usage.is_idle_for(HOUR));
        let request = usage.grants.one_more();
        assert_eq!(usage.open(), Some(VmUse::Grant));
        assert!(!usage.is_idle_for(HOUR));
        drop(request);
        usage.look(Run::Unheard, false, now, UnixMillis(0));
        assert!(!usage.is_idle_for(HOUR));
    }

    #[test]
    fn what_was_open_for_a_moment_between_two_looks_counts() {
        for by in [VmUse::Stream, VmUse::Grant] {
            let mut usage = Usage::default();
            usage.look(Run::Restarting, false, Millis(0), UnixMillis(0));
            let now = idle(&mut usage, Millis(0));
            let open = usage.opened(by, now, UnixMillis(7));
            assert_eq!(usage.open(), Some(by));
            drop(open);
            assert_eq!(usage.open(), None);
            assert_eq!(usage.idle.unused(), Millis(0));
            assert_eq!(usage.idle.last_use(), Some((by, UnixMillis(7))));
        }
    }
}
