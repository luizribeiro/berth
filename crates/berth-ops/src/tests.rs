//! Operations against a model of the host that refuses, crashes and forgets answers.

use std::collections::BTreeMap;

use berth_api::{Problem, ProblemCode};
use berth_fleet_core::ImageFacts;
use berth_privd_proto::{
    ActiveState, BundleProgram, CoreRequest, ExitRecord, HostRefusal, HostReply, HostRequest,
    HostResult, LAUNCH_VERSION, LaunchLimits, LaunchProcess, LaunchStop, PoolId, ProcessRole,
    RefusalKind, RenderedLaunch, StorageRequest, UnitState, UnitVerb, VolumeOp, VolumeReply,
};
use berth_spec::ImageRef;
use berth_types::{
    Blake3, Generation, GiB, ImageFormat, Incarnation, MiB, Millis, RuntimeId, Sha256, UnixMillis,
    VmId, VolumeId,
};
use proptest::prelude::*;

use crate::{
    Change, Effect, OwnVolume, Rendered, Saga, SagaIn, StepRecord, StepState, VmOp, VmSaga,
};

fn id(n: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [n; 10])
}

fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(1), [n; 10])
}

fn pool() -> PoolId {
    PoolId("default".parse().unwrap())
}

const SOURCE: u8 = 9;
const KEPT: u8 = 3;

fn launch(generation: u64) -> Box<RenderedLaunch> {
    Box::new(RenderedLaunch {
        v: LAUNCH_VERSION,
        vm: vm(1),
        generation: Generation(generation),
        runtime: RuntimeId(Blake3::of(b"bundle")),
        vmm: LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: Vec::new(),
        },
        sidecars: Vec::new(),
        net: None,
        resources: Vec::new(),
        limits: LaunchLimits {
            memory_max: MiB(512),
            tasks_max: 64,
            nofile: 256,
            cpu_weight: 100,
        },
        bringup_timeout: Millis(1_000),
        stop: LaunchStop {
            acpi: true,
            graceful: Millis(1_000),
            quit_grace: Millis(1_000),
        },
        backend: "fake".into(),
        native_digest: Blake3::of(b""),
    })
}

fn rendered() -> Rendered {
    let (vm, pool) = (vm(1), pool());
    Rendered {
        volumes: vec![
            VolumeOp::CreateOverlay {
                id: id(1),
                vm,
                pool: pool.clone(),
                base: Sha256::of(b"image"),
                size: GiB(10),
            },
            VolumeOp::CreateNvram {
                id: id(2),
                vm,
                pool,
            },
            VolumeOp::Attach { id: id(KEPT), vm },
        ],
        launch: launch(1),
    }
}

fn own() -> Vec<OwnVolume> {
    [(1, false), (2, false), (KEPT, true)]
        .map(|(n, keep)| OwnVolume { id: id(n), keep })
        .to_vec()
}

fn create(start: bool) -> VmOp {
    VmOp::Create {
        vm: vm(1),
        images: vec![ImageRef::Name("debian".parse().unwrap())],
        volumes: own(),
        autostart: None,
        start,
    }
}

fn delete() -> VmOp {
    VmOp::Delete {
        vm: vm(1),
        graceful: Millis(1_000),
        volumes: own(),
    }
}

fn change(generation: u64) -> Change {
    Change {
        launch: launch(generation),
        autostart: None,
    }
}

/// How the VMM behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vmm {
    Good,
    /// Dies while it starts.
    Broken,
    /// Only a kill stops it.
    Stubborn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct World {
    vmm: Vmm,
    now: Millis,
    account: bool,
    volumes: BTreeMap<VolumeId, Option<VmId>>,
    applied: Generation,
    unit: ActiveState,
    /// Polls until the unit changes, and to what.
    next: Option<(u32, ActiveState)>,
    journal: Vec<StepRecord>,
    starts: u32,
}

impl World {
    /// One volume of another VM and one of nobody.
    fn new(vmm: Vmm) -> Self {
        Self {
            vmm,
            now: Millis(1),
            account: false,
            volumes: BTreeMap::from([(id(SOURCE), Some(vm(SOURCE))), (id(KEPT), None)]),
            applied: Generation(0),
            unit: ActiveState::Inactive,
            next: None,
            journal: Vec::new(),
            starts: 0,
        }
    }

    /// As [`create`] leaves it.
    fn with_vm(vmm: Vmm, unit: ActiveState) -> Self {
        let mut world = Self::new(vmm);
        world.account = true;
        world.applied = Generation(1);
        world.unit = unit;
        for n in [1, 2, KEPT] {
            world.volumes.insert(id(n), Some(vm(1)));
        }
        world
    }

    fn has_no_vm(&self) -> bool {
        let empty = Self::new(self.vmm);
        !self.account
            && self.applied == empty.applied
            && self.volumes == empty.volumes
            && self.unit.is_down()
    }

    fn host(&mut self, request: HostRequest) -> HostResult {
        self.check_journal(&request);
        match request {
            HostRequest::Core(request) => self.core(request),
            HostRequest::Storage(StorageRequest::Volume(op)) => self
                .volume(op)
                .map(|()| HostReply::Volume(VolumeReply::Done)),
            other => panic!("{other:?}"),
        }
    }

    /// Whatever changes the host is announced first.
    fn check_journal(&self, request: &HostRequest) {
        let reads = matches!(
            request,
            HostRequest::Core(CoreRequest::UnitStates | CoreRequest::ExitRecord { .. })
        );
        let last = self.journal.last().map(|record| &record.state);
        assert!(reads || last.is_some_and(|state| *state != StepState::Done));
    }

    fn core(&mut self, request: CoreRequest) -> HostResult {
        match request {
            CoreRequest::AllocateUid { .. } => {
                self.account = true;
                return Ok(HostReply::Uid(1));
            }
            CoreRequest::Apply { launch, .. } => {
                assert!(self.account);
                let next = launch.generation.0 == self.applied.0 + 1;
                if !next && launch.generation != self.applied {
                    return Err(refusal(RefusalKind::Invalid));
                }
                self.applied = launch.generation;
            }
            CoreRequest::Unit { verb, .. } => self.verb(verb)?,
            CoreRequest::UnitStates => return Ok(HostReply::Units(self.poll())),
            CoreRequest::ExitRecord { .. } => {
                return Ok(HostReply::Exit(Some(ExitRecord {
                    incarnation: incarnation(),
                    code: Some(78),
                    signal: None,
                    oom: false,
                    at: UnixMillis(1),
                })));
            }
            CoreRequest::Forget { .. } => {
                if !self.unit.is_down() || self.volumes.values().any(|owner| *owner == Some(vm(1)))
                {
                    return Err(refusal(RefusalKind::Busy));
                }
                self.account = false;
                self.applied = Generation(0);
            }
            other => panic!("{other:?}"),
        }
        Ok(HostReply::Done)
    }

    fn verb(&mut self, verb: UnitVerb) -> Result<(), HostRefusal> {
        if self.applied == Generation(0) {
            return Err(refusal(RefusalKind::Missing));
        }
        match verb {
            UnitVerb::Start if self.unit.is_down() => {
                self.starts += 1;
                self.unit = ActiveState::Activating;
                self.next = Some(match self.vmm {
                    Vmm::Broken => (2, ActiveState::Failed),
                    _ => (3, ActiveState::Active),
                });
            }
            UnitVerb::Stop { .. } if !self.unit.is_down() => {
                self.unit = ActiveState::Deactivating;
                self.next = match self.vmm {
                    Vmm::Stubborn => None,
                    _ => Some((2, ActiveState::Inactive)),
                };
            }
            UnitVerb::Kill if !self.unit.is_down() => {
                self.unit = ActiveState::Deactivating;
                self.next = Some((1, ActiveState::Inactive));
            }
            UnitVerb::ResetFailed if self.unit == ActiveState::Failed => {
                self.unit = ActiveState::Inactive;
            }
            _ => {}
        }
        Ok(())
    }

    fn tick(&mut self) {
        match self.next.take() {
            Some((0, state)) => self.unit = state,
            Some((polls, state)) => self.next = Some((polls - 1, state)),
            None => {}
        }
    }

    fn poll(&mut self) -> Vec<UnitState> {
        self.tick();
        vec![UnitState {
            vm: vm(1),
            vmm: self.unit,
            proxy: ActiveState::Inactive,
            net: ActiveState::Inactive,
            generation: self.applied,
            incarnation: Some(incarnation()),
            invocation: String::new(),
        }]
    }

    fn volume(&mut self, op: VolumeOp) -> Result<(), HostRefusal> {
        if let Some(id) = op.creates() {
            assert!(self.account);
            self.volumes.insert(id, Some(vm(1)));
            return Ok(());
        }
        let (VolumeOp::Attach { id, .. } | VolumeOp::Detach { id, .. } | VolumeOp::Remove { id }) =
            op
        else {
            panic!("{op:?}");
        };
        let owner = self
            .volumes
            .get_mut(&id)
            .ok_or_else(|| refusal(RefusalKind::Missing))?;
        let ours = *owner == Some(vm(1));
        match op {
            VolumeOp::Attach { .. } if owner.is_some() && !ours => {
                return Err(refusal(RefusalKind::NotOwned));
            }
            VolumeOp::Attach { vm, .. } => *owner = Some(vm),
            _ if ours && !self.unit.is_down() => return Err(refusal(RefusalKind::Busy)),
            VolumeOp::Detach { .. } if ours => *owner = None,
            VolumeOp::Detach { .. } => {}
            _ => {
                assert!(ours, "removed the volume of someone else");
                self.volumes.remove(&id);
            }
        }
        Ok(())
    }
}

fn refusal(kind: RefusalKind) -> HostRefusal {
    HostRefusal::new(kind, format!("{kind:?}"))
}

fn incarnation() -> Incarnation {
    Incarnation::new(UnixMillis(1), [0; 10])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    /// berthd dies before the effect.
    CrashBefore,
    /// The effect happened, and berthd dies before it hears of it.
    CrashAfter,
    /// The effect is refused and changes nothing.
    Refuse,
}

/// Runs the operation to its end. Faults hit the first effects, one each.
fn run(world: &mut World, op: &VmOp, faults: &[Fault]) -> Result<(), Problem> {
    let mut faults = faults.iter().copied();
    let mut saga = VmSaga::new(op);
    let mut input = SagaIn::Begin;
    for _ in 0..2_000 {
        let mut effects = saga.step(world.now, input);
        assert_eq!(effects.len(), 1, "one effect at a time");
        let effect = effects.remove(0);
        if let Effect::Finish(result) = effect {
            assert_eq!(saga.step(world.now, SagaIn::Tick), []);
            return result;
        }
        let fault = faults.next().unwrap_or(Fault::None);
        let answer =
            (fault != Fault::CrashBefore).then(|| perform(world, effect, fault == Fault::Refuse));
        input = match (fault, answer) {
            (Fault::None | Fault::Refuse, Some(answer)) => {
                // Not for this effect.
                assert_eq!(saga.step(world.now, SagaIn::Begin), []);
                answer
            }
            _ => {
                saga = VmSaga::resume(op, &world.journal);
                SagaIn::Begin
            }
        };
    }
    panic!("the operation does not end: {:?}", world.journal);
}

fn perform(world: &mut World, effect: Effect, refuse: bool) -> SagaIn {
    let problem = || Problem::new(ProblemCode::Unavailable, "injected");
    match effect {
        Effect::Host(_) if refuse => SagaIn::Host(Err(refusal(RefusalKind::Io))),
        Effect::EnsureImage(_) if refuse => SagaIn::Image(Err(problem())),
        Effect::Render(_) if refuse => SagaIn::Rendered(Err(problem())),
        Effect::Host(request) => SagaIn::Host(world.host(request)),
        Effect::EnsureImage(_) => SagaIn::Image(Ok(ImageFacts {
            digest: Sha256::of(b"image"),
            format: ImageFormat::Qcow2,
            arch: None,
            size: 1,
            virtual_size: 1,
        })),
        Effect::Render(facts) => {
            assert_eq!(facts.len(), 1);
            SagaIn::Rendered(Ok(rendered()))
        }
        // The journal is the store itself, which has no failures to report.
        Effect::Journal(record) => {
            world.journal.push(record);
            SagaIn::Journaled
        }
        Effect::Wait(time) => {
            world.now = world.now.saturating_add(time);
            SagaIn::Tick
        }
        Effect::Vmm(_) | Effect::Finish(_) => panic!("{effect:?}"),
    }
}

fn steps(world: &World) -> Vec<(&str, &str)> {
    let state = |state: &StepState| match state {
        StepState::Intent => "intent",
        StepState::Done => "done",
        StepState::Failed(_) => "failed",
        StepState::RolledBack => "rolled back",
    };
    world
        .journal
        .iter()
        .map(|record| (record.step.as_str(), state(&record.state)))
        .collect()
}

#[test]
fn a_create_shows_its_steps() {
    let mut world = World::new(Vmm::Good);
    run(&mut world, &create(true), &[]).unwrap();
    let expected = ["image", "volumes", "apply", "start", "bringup"];
    let expected: Vec<_> = expected
        .iter()
        .flat_map(|step| [(*step, "intent"), (*step, "done")])
        .collect();
    assert_eq!(steps(&world), expected);
    assert_eq!(world.unit, ActiveState::Active);
    assert_eq!(world.volumes[&id(KEPT)], Some(vm(1)));
}

#[test]
fn a_vm_that_does_not_come_up_is_kept_and_says_why() {
    let mut world = World::new(Vmm::Broken);
    let problem = run(&mut world, &create(true), &[]).unwrap_err();
    assert_eq!(
        problem.detail,
        "the VM did not start: the VMM exited with status 78"
    );
    assert_eq!(world.applied, Generation(1));
    assert!(world.unit.is_down());
    assert_eq!(
        steps(&world)[8..],
        [
            ("bringup", "intent"),
            ("bringup", "failed"),
            ("bringup", "rolled back")
        ]
    );
}

#[test]
fn a_refused_attach_does_not_take_the_volume_from_its_owner() {
    let mut world = World::new(Vmm::Good);
    world.volumes.insert(id(KEPT), Some(vm(SOURCE)));
    let before = world.volumes.clone();
    let problem = run(&mut world, &create(true), &[]).unwrap_err();
    assert_eq!(problem.code, ProblemCode::Conflict);
    assert_eq!(world.volumes, before);
    assert!(!world.account);
}

#[test]
fn a_plan_with_an_unknown_volume_is_not_carried_out() {
    let mut op = create(true);
    if let VmOp::Create { volumes, .. } = &mut op {
        volumes.retain(|volume| volume.id != id(2));
    }
    let mut world = World::new(Vmm::Good);
    run(&mut world, &op, &[]).unwrap_err();
    assert!(world.has_no_vm());
}

#[test]
fn a_stubborn_vm_is_killed_in_the_end() {
    let mut world = World::with_vm(Vmm::Stubborn, ActiveState::Active);
    let stop = VmOp::Stop {
        vm: vm(1),
        graceful: Millis(90_000),
    };
    run(&mut world, &stop, &[]).unwrap();
    assert!(world.unit.is_down());
    assert!(world.now > Millis(90_000) && world.now < Millis(180_000));
}

#[test]
fn an_old_failure_is_not_taken_for_a_new_one() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Failed);
    let start = VmOp::Start {
        vm: vm(1),
        change: Some(change(2)),
    };
    run(&mut world, &start, &[]).unwrap();
    assert_eq!(world.unit, ActiveState::Active);
    assert_eq!(world.applied, Generation(2));
}

#[test]
fn operations_survive_storage() {
    for op in [
        create(true),
        delete(),
        VmOp::Reconfigure {
            vm: vm(1),
            volumes: rendered().volumes,
            change: change(2),
        },
    ] {
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(serde_json::from_str::<VmOp>(&json).unwrap(), op);
    }
}

fn faults() -> impl Strategy<Value = Vec<Fault>> {
    let fault = prop_oneof![
        8 => Just(Fault::None),
        1 => Just(Fault::CrashBefore),
        1 => Just(Fault::CrashAfter),
        1 => Just(Fault::Refuse),
    ];
    prop::collection::vec(fault, 0..60)
}

fn vmm() -> impl Strategy<Value = Vmm> {
    prop_oneof![Just(Vmm::Good), Just(Vmm::Broken), Just(Vmm::Stubborn)]
}

/// A refusal while cleaning up ends the operation, and the problem says so.
fn cleaned_up(problem: &Problem) -> bool {
    !problem.detail.contains("Cleaning up failed")
}

proptest! {
    #[test]
    fn a_create_makes_all_of_a_vm_or_nothing(faults in faults(), vmm in vmm(), start: bool) {
        let mut world = World::new(vmm);
        match run(&mut world, &create(start), &faults) {
            Ok(()) => {
                let expected = if start { ActiveState::Active } else { ActiveState::Inactive };
                assert_eq!(world.unit, expected);
                assert_eq!(world.applied, Generation(1));
                assert_eq!(world.volumes.len(), 4);
            }
            Err(problem) if cleaned_up(&problem) => {
                let started = world.starts > 0
                    || world.journal.iter().any(|record| record.step == "start");
                assert_eq!(world.has_no_vm(), !started, "{problem:?}");
            }
            Err(_) => {}
        }
        // Whatever happened, one delete without faults removes it all.
        world.journal.clear();
        run(&mut world, &delete(), &[]).unwrap();
        assert!(world.has_no_vm());
    }

    #[test]
    fn a_delete_can_be_repeated_until_it_works(faults in faults(), vmm in vmm(), running: bool) {
        let unit = if running { ActiveState::Active } else { ActiveState::Failed };
        let mut world = World::with_vm(vmm, unit);
        if run(&mut world, &delete(), &faults).is_err() {
            world.journal.clear();
            run(&mut world, &delete(), &[]).unwrap();
        }
        assert!(world.has_no_vm());
    }

    #[test]
    fn a_restart_ends_with_the_new_generation(faults in faults()) {
        let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
        let op = VmOp::Restart {
            vm: vm(1),
            graceful: Millis(1_000),
            change: Some(change(2)),
        };
        if run(&mut world, &op, &faults).is_ok() {
            assert_eq!(world.unit, ActiveState::Active);
            assert_eq!(world.applied, Generation(2));
            assert!(world.starts >= 1);
        }
        assert_eq!(world.volumes.len(), 4);
    }

    #[test]
    fn a_failed_clone_leaves_only_the_original(faults in faults()) {
        let mut world = World::new(Vmm::Good);
        world.volumes.remove(&id(KEPT));
        let op = VmOp::Clone {
            vm: vm(1),
            volumes: vec![VolumeOp::Copy { from: id(SOURCE), id: id(1), vm: vm(1), pool: pool() }],
            change: change(1),
        };
        match run(&mut world, &op, &faults) {
            Ok(()) => assert_eq!(world.volumes.len(), 2),
            Err(problem) if cleaned_up(&problem) => {
                assert_eq!(world.volumes.len(), 1);
                assert!(!world.account);
            }
            Err(_) => {}
        }
        assert_eq!(world.volumes[&id(SOURCE)], Some(vm(SOURCE)));
    }

    /// A crash after the start was recorded must not start the VM a second time.
    #[test]
    fn a_recorded_start_is_not_repeated(crashes in 0..20usize) {
        let mut faults = vec![Fault::None; crashes];
        faults.push(Fault::CrashAfter);
        let mut world = World::new(Vmm::Good);
        run(&mut world, &create(true), &faults).unwrap();
        assert_eq!(world.starts, 1);
    }
}
