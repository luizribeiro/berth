//! For how long each VM has been stopped that does not stay for good.

use std::{collections::BTreeMap, sync::Arc};

use roost_api::Problem;
use roost_node_core::StoppedCounter;
use roost_store::{Expect, Record, StoreError, Tx, Versioned};
use roost_types::{Incarnation, Millis, UnixMillis, VmId, VmUse};
use serde::{Deserialize, Serialize};

use crate::{Node, records::VmRow};

/// By how much the count of a VM may be wrong after a crash of roostd. It would be too low then.
const WRITE_AGAIN: Millis = Millis(5 * 60 * 1_000);

/// Not part of [`VmRow`], because each write of that is a new version of the VM for everybody who
/// compares versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmActivity {
    pub vm: VmId,
    /// The last run of the VM when this was counted. It says nothing about the time after another one.
    pub run: Option<Incarnation>,
    /// Whether the node saw that somebody wanted that run to end, or that its guest ended it. It
    /// cannot be worked out later: a host that shuts down, a VMM that somebody killed and a guest that
    /// powered off can leave the same behind. Only then may the VM go sooner than in a week.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end_was_wanted: bool,
    /// Whether somebody has wanted that run to go on since the last stop of it began, other than an idle
    /// stop that its guest refused. They asked for a start, or used the VM after an idle stop had asked
    /// its guest, and that may go down for the stop all the same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_to_go_on: bool,
    /// The `keepStoppedSeconds` that whoever ended that run could know of, if it is less than an hour:
    /// the one when the node last saw the run up or began to stop it, or the longest since. If the VM
    /// is to go sooner than that now, nobody has said so by stopping it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_seconds: Option<u64>,
    /// For how long the VM has been stopped since then.
    pub stopped: Millis,
}

impl VmActivity {
    pub fn counter(&self) -> StoppedCounter {
        StoppedCounter::resume(
            self.run,
            self.end_was_wanted,
            self.is_to_go_on,
            self.expected_seconds,
            self.stopped,
        )
    }
}

impl Record for VmActivity {
    const KIND: &'static str = "vm_activity";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

/// The VM is gone, or its count is at zero.
pub fn forget(tx: &mut Tx<'_>, vm: VmId) -> Result<(), StoreError> {
    match tx.delete::<VmActivity>(&vm.to_string(), Expect::Any) {
        Err(StoreError::Missing) => Ok(()),
        forgotten => forgotten,
    }
}

impl Node {
    /// Part of every step in which somebody changes a VM, so that nobody loses the VM to what was
    /// counted before. After the change has been written, because what the spec says then counts.
    pub fn saw_change(&self, tx: &mut Tx<'_>, vm: VmId) -> Result<(), StoreError> {
        self.saw_use(vm, VmUse::Change);
        let stored = tx.get::<VmRow>(&vm.to_string())?;
        let brief = stored.and_then(|stored| stored.record.kept_briefly());
        self.note(tx, vm, |known| known.lasts(brief))
    }

    /// Part of the step in which somebody or the node begins to stop a VM.
    pub fn stop_begins(&self, tx: &mut Tx<'_>, row: &VmRow) -> Result<(), StoreError> {
        let (run, brief) = (row.last_run, row.kept_briefly());
        self.note(tx, row.id, |known| known.stop_begins(run, brief))
    }

    /// Changes what the node knows of the last run of a VM. In the same step for the next roostd, which
    /// may be the one that sees the end.
    fn note(
        &self,
        tx: &mut Tx<'_>,
        vm: VmId,
        change: impl FnOnce(&mut StoppedCounter),
    ) -> Result<(), StoreError> {
        change(&mut self.state().watches.entry(vm).or_default().stopped);
        let says_more = |now: &VmActivity| {
            now.end_was_wanted || now.is_to_go_on || now.expected_seconds.is_some()
        };
        match self.activity(vm).filter(says_more) {
            Some(now) => tx.put(&now, Expect::Any).map(drop),
            None => forget(tx, vm),
        }
    }

    /// Part of the step in which the last run of a VM ends the way that somebody wanted.
    pub fn end_was_wanted(
        &self,
        tx: &mut Tx<'_>,
        vm: VmId,
        run: Incarnation,
    ) -> Result<(), StoreError> {
        self.note(tx, vm, |known| known.ends(run))
    }

    /// Part of every step in which somebody wants the last run of a VM to go on.
    pub fn goes_on(&self, tx: &mut Tx<'_>, row: &VmRow) -> Result<(), StoreError> {
        self.note(tx, row.id, |known| known.goes_on(row.last_run))
    }

    /// Somebody asks for a start. Before anything can refuse it, because whoever is told no has to find
    /// the VM when they try again, also if roostd ends meanwhile.
    pub async fn start_is_asked(self: &Arc<Self>, vm: VmId) -> Result<(), Problem> {
        let node = self.clone();
        let write = self.deps.store.write(move |tx| {
            let stored = tx.get::<VmRow>(&vm.to_string())?;
            stored.map_or(Ok(()), |stored| node.goes_on(tx, &stored.record))
        });
        Ok(write.await?)
    }

    /// Part of every step after which somebody would miss the VM, however its last run ended: it is to
    /// run again, or would have if the node had not given it up, or gets the disks of another time.
    pub fn is_wanted(&self, tx: &mut Tx<'_>, vm: VmId) -> Result<(), StoreError> {
        self.note(tx, vm, StoppedCounter::is_missed)
    }

    /// Whether a VM that is down has been so for as long as it is kept then.
    pub fn is_left(&self, row: &VmRow) -> bool {
        self.activity(row.id).is_some_and(|now| {
            let kept_for = row.kept_for(&now.counter());
            kept_for.is_some_and(|time| now.stopped >= time)
        })
    }

    /// When a VM that is down goes, if nobody wants it before that.
    pub fn delete_at(&self, row: &VmRow) -> Option<UnixMillis> {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let state = self.state();
        let watch = state.watches.get(&row.id)?;
        let stopped = &watch.stopped;
        if stopped.run() != row.last_run || row.lock.is_some() {
            return None;
        }
        let left_at = stopped.reaches(row.kept_for(stopped)?)?;
        Some(wall.after(watch.not_before_retry(left_at).saturating_sub(now)))
    }

    /// For how long a VM that is down is kept, and why, if its spec says less.
    pub fn kept_longer(&self, row: &VmRow) -> Option<String> {
        let is_so = |now: &VmActivity| now.run == row.last_run && row.lock.is_none();
        let now = self.activity(row.id).filter(is_so)?;
        row.kept_longer(&now.counter())
    }

    /// What an earlier look or an earlier roostd wrote down.
    pub async fn activities(&self) -> Result<BTreeMap<VmId, VmActivity>, Problem> {
        let known = self.readable::<VmActivity>().await?.into_iter();
        Ok(known
            .map(|stored| (stored.record.vm, stored.record))
            .collect())
    }

    /// Writes down for how long the VMs have been stopped, where what is `known` is far off, says
    /// something else of how the run ended, or is of another run: that one is the last one again if
    /// nobody writes down how this one ends.
    pub async fn note_stopped(
        self: &Arc<Self>,
        rows: &[Versioned<VmRow>],
        known: &BTreeMap<VmId, VmActivity>,
    ) -> Result<(), Problem> {
        let is_far_off = |now: &VmActivity| {
            let known = known.get(&now.vm);
            let stopped = known.map_or(Millis(0), |known| known.stopped);
            let says = |of: &VmActivity| VmActivity {
                stopped: Millis(0),
                ..*of
            };
            known.is_some_and(|known| says(known) != says(now))
                || stopped.0.abs_diff(now.stopped.0) > WRITE_AGAIN.0
        };
        let vms = rows.iter().map(|stored| stored.record.id);
        let far_off: Vec<_> = vms
            .filter(|vm| self.activity(*vm).is_some_and(|now| is_far_off(&now)))
            .collect();
        if far_off.is_empty() {
            return Ok(());
        }
        let node = self.clone();
        let write = self.deps.store.write(move |tx| {
            for vm in far_off {
                // Somebody may have deleted or changed it since.
                let is_there = tx.get::<VmRow>(&vm.to_string())?.is_some();
                if let Some(now) = node.activity(vm).filter(|_| is_there) {
                    tx.put(&now, Expect::Any)?;
                }
            }
            Ok(())
        });
        Ok(write.await?)
    }

    pub fn activity(&self, vm: VmId) -> Option<VmActivity> {
        let stopped = self.state().watches.get(&vm)?.stopped;
        Some(VmActivity {
            vm,
            run: stopped.run(),
            end_was_wanted: stopped.end_was_wanted(),
            is_to_go_on: stopped.is_to_go_on(),
            expected_seconds: stopped.expected(),
            stopped: stopped.stopped(),
        })
    }
}
