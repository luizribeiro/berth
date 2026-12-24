use std::collections::BTreeMap;

use berth_privd_proto::{ActiveState, UnitState};
use berth_spec::RunStrategy;
use berth_types::{Millis, UnixMillis, VmId};

/// What the node's record of a VM says about its unit. Times are on the monotonic clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesiredVm {
    pub vm: VmId,
    /// The last thing a user asked for was that it runs.
    pub should_run: bool,
    pub strategy: RunStrategy,
    /// The last run ended by itself and without an error. False when the host went down with it.
    pub ended_well: bool,
    /// Not before this. See [`Backoff`].
    pub restart_at: Millis,
    /// The end of its time to live. See [`rearm`].
    pub reap_at: Option<Millis>,
    /// berthd holds the control connection of the running VM.
    pub adopted: bool,
    /// An operation is in flight, and it alone decides.
    pub busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Take over a running VM without touching it.
    Adopt(VmId),
    Start(VmId),
    /// The VM outlived its time to live.
    Reap(VmId),
    /// A unit without a record. Reported and never touched.
    ReportOrphan(VmId),
}

/// Never stops a VM: one that runs against its record may still be somebody's.
pub fn plan_reconcile(
    desired: &[DesiredVm],
    units: &[UnitState],
    now: Millis,
) -> Vec<ReconcileAction> {
    let states: BTreeMap<_, _> = units.iter().map(|unit| (unit.vm, unit.vmm)).collect();
    let known = desired.iter().map(|vm| vm.vm).collect::<Vec<_>>();
    let orphans = states
        .iter()
        .filter(|(vm, state)| !state.is_down() && !known.contains(vm))
        .map(|(vm, _)| ReconcileAction::ReportOrphan(*vm));
    desired
        .iter()
        .filter(|vm| !vm.busy)
        .filter_map(|vm| {
            let state = states.get(&vm.vm).copied();
            plan_vm(vm, state.unwrap_or(ActiveState::Inactive), now)
        })
        .chain(orphans)
        .collect()
}

fn plan_vm(vm: &DesiredVm, state: ActiveState, now: Millis) -> Option<ReconcileAction> {
    if vm.reap_at.is_some_and(|at| at <= now) {
        return Some(ReconcileAction::Reap(vm.vm));
    }
    match state {
        ActiveState::Active => (!vm.adopted).then_some(ReconcileAction::Adopt(vm.vm)),
        // Settles by itself.
        ActiveState::Activating | ActiveState::Deactivating => None,
        ActiveState::Inactive | ActiveState::Failed => {
            let wanted = match vm.strategy {
                RunStrategy::Always => true,
                RunStrategy::RerunOnFailure => !vm.ended_well,
                RunStrategy::Manual | RunStrategy::Halted => false,
            };
            (wanted && vm.should_run && vm.restart_at <= now)
                .then_some(ReconcileAction::Start(vm.vm))
        }
    }
}

/// How long to wait before a VM is started again by itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    const FIRST: Millis = Millis(1_000);
    const LONGEST: Millis = Millis(300_000);
    /// A VM that ran for so long did start well.
    const HEALTHY: Millis = Millis(600_000);

    /// `ran_for` is how long the VM ran before it ended.
    pub fn next(&mut self, ran_for: Millis) -> Millis {
        if ran_for >= Self::HEALTHY {
            self.failures = 0;
        }
        let factor = 1u64.checked_shl(self.failures).unwrap_or(u64::MAX);
        self.failures = self.failures.saturating_add(1);
        Millis(Self::FIRST.0.saturating_mul(factor)).min(Self::LONGEST)
    }
}

/// Turns a stored end of life into a point on the monotonic clock of this boot. The wall clock may
/// be far off right after a boot without a battery, so a VM never gets more than its whole time
/// again.
pub fn rearm(expires_at: UnixMillis, ttl: Millis, wall: UnixMillis, now: Millis) -> Millis {
    let left = Millis(expires_at.saturating_sub(wall).0);
    now.saturating_add(left.min(ttl))
}

#[cfg(test)]
mod tests {
    use berth_types::Generation;
    use proptest::prelude::*;

    use super::*;

    fn vm(n: u8) -> VmId {
        VmId::new(UnixMillis(1), [n; 10])
    }

    fn unit(n: u8, vmm: ActiveState) -> UnitState {
        UnitState {
            vm: vm(n),
            vmm,
            proxy: ActiveState::Active,
            net: ActiveState::Inactive,
            generation: Generation(1),
            incarnation: None,
            invocation: String::new(),
        }
    }

    fn desired(n: u8) -> DesiredVm {
        DesiredVm {
            vm: vm(n),
            should_run: true,
            strategy: RunStrategy::Always,
            ended_well: false,
            restart_at: Millis(0),
            reap_at: None,
            adopted: false,
            busy: false,
        }
    }

    #[test]
    fn running_vms_are_adopted_once_and_orphans_only_reported() {
        let records = [
            desired(1),
            DesiredVm {
                adopted: true,
                ..desired(2)
            },
            desired(4),
        ];
        let units = [
            unit(1, ActiveState::Active),
            unit(2, ActiveState::Active),
            unit(3, ActiveState::Active),
            unit(4, ActiveState::Activating),
            unit(5, ActiveState::Failed),
        ];
        assert_eq!(
            plan_reconcile(&records, &units, Millis(0)),
            [
                ReconcileAction::Adopt(vm(1)),
                ReconcileAction::ReportOrphan(vm(3)),
            ]
        );
    }

    #[test]
    fn a_vm_is_started_again_as_its_strategy_says() {
        use RunStrategy::{Always, Halted, Manual, RerunOnFailure};
        for (strategy, ended_well, starts) in [
            (Always, false, true),
            (Always, true, true),
            (RerunOnFailure, false, true),
            (RerunOnFailure, true, false),
            (Manual, false, false),
            (Halted, false, false),
        ] {
            let record = DesiredVm {
                strategy,
                ended_well,
                restart_at: Millis(5),
                ..desired(1)
            };
            let plan = |record, now| plan_reconcile(&[record], &[], Millis(now));
            assert_eq!(plan(record.clone(), 4), []);
            let expected: &[_] = if starts {
                &[ReconcileAction::Start(vm(1))]
            } else {
                &[]
            };
            assert_eq!(plan(record.clone(), 5), expected);
            let stopped = DesiredVm {
                should_run: false,
                ..record
            };
            assert_eq!(plan(stopped, 5), []);
        }
    }

    #[test]
    fn a_vm_ends_with_its_time_whatever_its_state() {
        for state in [ActiveState::Active, ActiveState::Failed] {
            let records = [DesiredVm {
                reap_at: Some(Millis(10)),
                adopted: true,
                should_run: false,
                ..desired(1)
            }];
            let units = [unit(1, state)];
            assert_eq!(plan_reconcile(&records, &units, Millis(9)), []);
            assert_eq!(
                plan_reconcile(&records, &units, Millis(10)),
                [ReconcileAction::Reap(vm(1))]
            );
        }
    }

    #[test]
    fn restarts_slow_down_until_a_run_lasts() {
        let mut backoff = Backoff::default();
        let waits: Vec<_> = (0..10).map(|_| backoff.next(Millis(100)).0).collect();
        assert_eq!(waits[..4], [1_000, 2_000, 4_000, 8_000]);
        assert_eq!(waits[9], 300_000);
        for _ in 0..100 {
            assert_eq!(backoff.next(Millis(100)), Millis(300_000));
        }
        assert_eq!(backoff.next(Millis(600_000)), Millis(1_000));
    }

    #[test]
    fn a_wrong_clock_never_prolongs_a_life() {
        let (created, ttl) = (UnixMillis(1_000_000), Millis(60_000));
        let expires = created.after(ttl);
        let at = |wall| rearm(expires, ttl, UnixMillis(wall), Millis(7));
        assert_eq!(at(1_020_000), Millis(40_007));
        assert_eq!(at(2_000_000), Millis(7));
        assert_eq!(at(0), Millis(60_007));
    }

    proptest! {
        /// Reality after a plan needs no second plan.
        #[test]
        fn a_plan_settles(
            vms in prop::collection::vec((any::<[bool; 4]>(), 0..5usize, 0..4usize), 0..6),
        ) {
            let states = [
                ActiveState::Inactive,
                ActiveState::Activating,
                ActiveState::Active,
                ActiveState::Deactivating,
                ActiveState::Failed,
            ];
            let strategies = [
                RunStrategy::Always,
                RunStrategy::RerunOnFailure,
                RunStrategy::Manual,
                RunStrategy::Halted,
            ];
            let mut records = Vec::new();
            let mut units = Vec::new();
            for (n, ([should_run, ended_well, busy, recorded], state, strategy)) in (1..).zip(vms) {
                units.push(unit(n, states[state]));
                if recorded {
                    records.push(DesiredVm {
                        should_run,
                        ended_well,
                        busy,
                        strategy: strategies[strategy],
                        ..desired(n)
                    });
                }
            }
            for action in plan_reconcile(&records, &units, Millis(0)) {
                match action {
                    ReconcileAction::Adopt(vm) => {
                        let record = records.iter_mut().find(|record| record.vm == vm).unwrap();
                        assert!(!record.busy);
                        record.adopted = true;
                    }
                    ReconcileAction::Start(vm) => {
                        let unit = units.iter_mut().find(|unit| unit.vm == vm).unwrap();
                        assert!(unit.vmm.is_down());
                        unit.vmm = ActiveState::Activating;
                    }
                    ReconcileAction::ReportOrphan(vm) => {
                        assert!(records.iter().all(|record| record.vm != vm));
                        units.retain(|unit| unit.vm != vm);
                    }
                    ReconcileAction::Reap(_) => panic!("nothing has a time to live"),
                }
            }
            assert_eq!(plan_reconcile(&records, &units, Millis(0)), []);
        }
    }
}
