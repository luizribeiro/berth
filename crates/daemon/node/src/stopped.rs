//! For how long each VM has been stopped that does not stay for good.

use std::{collections::BTreeMap, sync::Arc};

use roost_api::Problem;
use roost_node_core::StoppedCounter;
use roost_store::{Expect, Record, StoreError, Tx, Versioned};
use roost_types::{Incarnation, Millis, VmId, VmUse};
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
    /// For how long the VM has been stopped since then.
    pub stopped: Millis,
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
    /// Part of every step in which somebody changes a VM or its power, so that nobody loses the VM to
    /// what was counted before.
    pub fn saw_change(&self, tx: &mut Tx<'_>, vm: VmId) -> Result<(), StoreError> {
        forget(tx, vm)?;
        self.saw_use(vm, VmUse::Change);
        let mut state = self.state();
        state.watches.entry(vm).or_default().stopped = Some(StoppedCounter::default());
        Ok(())
    }

    /// What an earlier look or an earlier roostd wrote down.
    pub async fn activities(&self) -> Result<BTreeMap<VmId, VmActivity>, Problem> {
        let known = self.readable::<VmActivity>().await?.into_iter();
        Ok(known
            .map(|stored| (stored.record.vm, stored.record))
            .collect())
    }

    /// Writes down for how long the VMs have been stopped, where what is `known` is far off.
    pub async fn note_stopped(
        self: &Arc<Self>,
        rows: &[Versioned<VmRow>],
        known: &BTreeMap<VmId, VmActivity>,
    ) -> Result<(), Problem> {
        let is_far_off = |now: &VmActivity| {
            let known = known.get(&now.vm).filter(|known| known.run == now.run);
            let known = known.map_or(Millis(0), |known| known.stopped);
            known.0.abs_diff(now.stopped.0) > WRITE_AGAIN.0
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

    fn activity(&self, vm: VmId) -> Option<VmActivity> {
        let stopped = self.state().watches.get(&vm)?.stopped?;
        Some(VmActivity {
            vm,
            run: stopped.run(),
            stopped: stopped.stopped(),
        })
    }
}
