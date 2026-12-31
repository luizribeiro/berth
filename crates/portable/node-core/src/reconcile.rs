use std::collections::BTreeMap;

use roost_privd_proto::{ActiveState, UnitState};
use roost_spec::RunStrategy;
use roost_types::{Millis, OnExpire, UnixMillis, VmId};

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
    /// The end of its time to live, and what happens then. See [`rearm`].
    pub ends: Option<(Millis, OnExpire)>,
    /// It runs or waits for its restart, and nobody has used it for as long as its spec says.
    pub is_unused: bool,
    /// It is down, and has been for as long as it is kept then.
    pub is_left: bool,
    /// roostd holds the control connection of the running VM.
    pub adopted: bool,
    /// An operation is in flight, and it alone decides.
    pub busy: bool,
}

impl DesiredVm {
    /// Whether it starts again without anybody asking for that, once it is down.
    pub fn comes_back(&self, now: Millis) -> bool {
        let is_over = self.ends.is_some_and(|(at, _)| at <= now);
        self.should_run && !is_over && starts_again(self.strategy, self.ended_well)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Take over a running VM without touching it.
    Adopt(VmId),
    Start(VmId),
    /// The VM is still up when its time is over, and keeps its disks.
    Stop(VmId),
    /// Nobody uses the VM, so its guest may shut down, or it stays down if it is that already.
    StopIdle(VmId),
    /// The VM is not to stay when its time is over.
    Reap(VmId),
    /// Nobody started the VM again for so long that it goes.
    ReapStopped(VmId),
    /// A unit without a record. Reported and never touched.
    ReportOrphan(VmId),
}

/// Stops a VM only when its time is over or nobody uses it: one that runs against its record may still
/// be somebody's.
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
    match vm.ends {
        Some((at, OnExpire::Delete)) if at <= now => return Some(ReconcileAction::Reap(vm.vm)),
        // Down, it waits for somebody to give it more time.
        Some((at, OnExpire::Stop)) if at <= now => {
            return (state == ActiveState::Active).then_some(ReconcileAction::Stop(vm.vm));
        }
        _ => {}
    }
    match state {
        ActiveState::Active if !vm.adopted => Some(ReconcileAction::Adopt(vm.vm)),
        ActiveState::Active => vm.is_unused.then_some(ReconcileAction::StopIdle(vm.vm)),
        // Settles by itself.
        ActiveState::Activating | ActiveState::Deactivating => None,
        ActiveState::Inactive | ActiveState::Failed if vm.comes_back(now) => {
            // A VM that crashes over and over would never end if starts by roostd came first.
            if vm.is_unused {
                Some(ReconcileAction::StopIdle(vm.vm))
            } else {
                (vm.restart_at <= now).then_some(ReconcileAction::Start(vm.vm))
            }
        }
        ActiveState::Inactive | ActiveState::Failed => {
            vm.is_left.then_some(ReconcileAction::ReapStopped(vm.vm))
        }
    }
}

/// Whether a VM that ended by itself is started again.
pub const fn starts_again(strategy: RunStrategy, ended_well: bool) -> bool {
    match strategy {
        RunStrategy::Always => true,
        RunStrategy::RerunOnFailure => !ended_well,
        RunStrategy::Manual | RunStrategy::Halted => false,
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
    use proptest::prelude::*;
    use roost_types::Generation;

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
            damage: None,
        }
    }

    fn desired(n: u8) -> DesiredVm {
        DesiredVm {
            vm: vm(n),
            should_run: true,
            strategy: RunStrategy::Always,
            ended_well: false,
            restart_at: Millis(0),
            ends: None,
            is_unused: false,
            is_left: false,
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
    fn a_vm_ends_with_its_time_and_only_one_that_stays_can_wait() {
        let reap = &[ReconcileAction::Reap(vm(1))][..];
        let stop = &[ReconcileAction::Stop(vm(1))][..];
        for (end, state, expected) in [
            (OnExpire::Delete, ActiveState::Active, reap),
            (OnExpire::Delete, ActiveState::Failed, reap),
            (OnExpire::Stop, ActiveState::Active, stop),
            (OnExpire::Stop, ActiveState::Activating, &[]),
            (OnExpire::Stop, ActiveState::Deactivating, &[]),
            (OnExpire::Stop, ActiveState::Failed, &[]),
            (OnExpire::Stop, ActiveState::Inactive, &[]),
        ] {
            let records = [DesiredVm {
                ends: Some((Millis(10), end)),
                adopted: true,
                restart_at: Millis(10),
                ..desired(1)
            }];
            let units = [unit(1, state)];
            assert_eq!(plan_reconcile(&records, &units, Millis(9)), []);
            let plan = plan_reconcile(&records, &units, Millis(10));
            assert_eq!(plan, expected, "{end} {state:?}");
        }
    }

    #[test]
    fn only_a_vm_that_runs_and_is_heard_is_stopped_as_unused_and_its_end_comes_first() {
        let unused = DesiredVm {
            is_unused: true,
            adopted: true,
            ..desired(1)
        };
        let idle = [ReconcileAction::StopIdle(vm(1))];
        let plan = |vm: &DesiredVm, state| {
            plan_reconcile(std::slice::from_ref(vm), &[unit(1, state)], Millis(10))
        };
        assert_eq!(plan(&unused, ActiveState::Active), idle);
        // Also against its record, as after a stop that its guest did not carry out.
        let stopped = DesiredVm {
            should_run: false,
            ..unused.clone()
        };
        assert_eq!(plan(&stopped, ActiveState::Active), idle);
        for state in [ActiveState::Activating, ActiveState::Deactivating] {
            assert_eq!(plan(&unused, state), []);
        }
        let unheard = DesiredVm {
            adopted: false,
            ..unused.clone()
        };
        let adopt = [ReconcileAction::Adopt(vm(1))];
        assert_eq!(plan(&unheard, ActiveState::Active), adopt);
        let busy = DesiredVm {
            busy: true,
            ..unused.clone()
        };
        assert_eq!(plan(&busy, ActiveState::Active), []);
        for (end, expected) in [
            (OnExpire::Delete, ReconcileAction::Reap(vm(1))),
            (OnExpire::Stop, ReconcileAction::Stop(vm(1))),
        ] {
            let over = DesiredVm {
                ends: Some((Millis(10), end)),
                ..unused.clone()
            };
            assert_eq!(plan(&over, ActiveState::Active), [expected]);
        }
    }

    #[test]
    fn a_vm_that_crashed_and_that_nobody_uses_is_not_started_again() {
        for restart_at in [Millis(0), Millis(11)] {
            let waits = DesiredVm {
                is_unused: true,
                restart_at,
                ..desired(1)
            };
            let units = [unit(1, ActiveState::Failed)];
            assert_eq!(
                plan_reconcile(&[waits], &units, Millis(10)),
                [ReconcileAction::StopIdle(vm(1))]
            );
        }
    }

    #[test]
    fn only_a_vm_that_is_down_and_stays_so_goes_because_it_was_stopped() {
        let left = DesiredVm {
            is_left: true,
            should_run: false,
            ..desired(1)
        };
        let plan = |vm: &DesiredVm, state| {
            plan_reconcile(std::slice::from_ref(vm), &[unit(1, state)], Millis(10))
        };
        let reap = [ReconcileAction::ReapStopped(vm(1))];
        assert_eq!(plan(&left, ActiveState::Inactive), reap);
        assert_eq!(plan(&left, ActiveState::Failed), reap);
        assert_eq!(
            plan_reconcile(std::slice::from_ref(&left), &[], Millis(10)),
            reap
        );
        for state in [
            ActiveState::Activating,
            ActiveState::Active,
            ActiveState::Deactivating,
        ] {
            assert!(!plan(&left, state).contains(&reap[0]), "{state:?}");
        }
        let busy = DesiredVm {
            busy: true,
            ..left.clone()
        };
        let restarts = DesiredVm {
            should_run: true,
            restart_at: Millis(11),
            ..left
        };
        for waits in [busy, restarts] {
            assert_eq!(plan(&waits, ActiveState::Inactive), []);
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
                    ReconcileAction::Stop(_)
                    | ReconcileAction::StopIdle(_)
                    | ReconcileAction::ReapStopped(_)
                    | ReconcileAction::Reap(_) => panic!("nothing has a time to live"),
                }
            }
            assert_eq!(plan_reconcile(&records, &units, Millis(0)), []);
        }
    }
}
