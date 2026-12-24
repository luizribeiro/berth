//! Makes the VMs follow their records without anybody asking.

use std::{sync::Arc, time::Duration};

use berth_api::Problem;
use berth_fleet_core::Capacity;

use crate::{Node, State};

/// How long the node waits before it tries again what did not work.
const EVERY: Duration = Duration::from_secs(2);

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
        self.follow_settings();
        self.forget_lapsed();
        for row in self.rows().await? {
            if let Some(lock) = &row.record.lock {
                self.pick_up(lock.operation).await?;
            }
        }
        self.release_grants().await
    }

    /// What the owner of the node decided since the last look.
    fn follow_settings(&self) {
        let Ok(fleet) = self.deps.late.fleet() else {
            return;
        };
        let settings = fleet.own_settings();
        let (has, offers) = (self.platform.capacity, settings.capacity);
        self.state().ledger.set_capacity(Capacity {
            vcpus: offers.vcpus.unwrap_or(has.vcpus).min(has.vcpus),
            memory: offers.memory.unwrap_or(has.memory).min(has.memory),
            disk: offers.disk.unwrap_or(has.disk).min(has.disk),
        });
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
