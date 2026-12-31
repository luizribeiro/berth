//! Operations against a model of the host that refuses, crashes and forgets answers.

use std::collections::BTreeMap;

use proptest::prelude::*;
use roost_api::{DesiredPower, Problem, ProblemCode};
use roost_fleet_core::ImageFacts;
use roost_privd_proto::{
    ActiveState, BundleProgram, CoreRequest, ExitRecord, HostRefusal, HostReply, HostRequest,
    HostResult, LAUNCH_VERSION, LaunchLimits, LaunchProcess, LaunchStop, PoolId, ProcessRole,
    RefusalKind, RenderedLaunch, StorageRequest, UnitState, UnitVerb, VolumeOp, VolumeReply,
};
use roost_spec::ImageRef;
use roost_types::{
    BackupId, Blake3, Generation, GiB, ImageFormat, Incarnation, MiB, Millis, RuntimeId, Sha256,
    UnixMillis, VmId, VolumeId,
};
use roost_vmm_proto::{Ack, AgentCommand, AgentRefusal, BackendError, Phase, VmmCommand, VmmEvent};

use crate::{
    Define, Effect, Errand, OwnVolume, Pause, Rendered, SagaIn, StepRecord, StepState, VmOp, VmSaga,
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
            agent: true,
            graceful: Millis(1_000),
            quit_grace: Millis(1_000),
        },
        backend: "fake".into(),
        native_digest: Blake3::of(b""),
    })
}

fn rendered(generation: u64) -> Rendered {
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
        launch: launch(generation),
    }
}

fn own() -> Vec<OwnVolume> {
    [(1, false), (2, false), (KEPT, true)]
        .map(|(n, keep)| OwnVolume { id: id(n), keep })
        .to_vec()
}

fn define() -> Define {
    Define {
        images: vec![ImageRef::Name("debian".parse().unwrap())],
        volumes: own(),
        ..Define::default()
    }
}

/// Only the launch file changes.
fn next_generation() -> Define {
    Define::default()
}

fn create(start: bool) -> VmOp {
    VmOp::Create {
        vm: vm(1),
        define: define(),
        start,
    }
}

fn stop_idle() -> VmOp {
    VmOp::StopIdle {
        vm: vm(1),
        run: incarnation(),
        graceful: Millis(1_000),
        before: DesiredPower::Running,
        again: false,
        is_to_go_on: false,
    }
}

fn delete() -> VmOp {
    VmOp::Delete {
        vm: vm(1),
        graceful: Millis(1_000),
        volumes: own(),
    }
}

fn backup(pause: bool) -> VmOp {
    backup_with(pause, None)
}

fn backup_with(pause: bool, define: Option<Define>) -> VmOp {
    let pause = pause.then_some(Pause {
        graceful: Millis(1_000),
        define,
    });
    VmOp::Backup {
        vm: vm(1),
        backup: BackupId::new(UnixMillis(1), [0; 10]),
        root: "vault".parse().unwrap(),
        pause,
    }
}

/// The disk of the VM and its variables come from the backup.
fn restore(exists: bool) -> VmOp {
    let new = [4, 5].map(|n| OwnVolume {
        id: id(n),
        keep: false,
    });
    let old = [(1, true), (2, false)].map(|(n, keep)| OwnVolume { id: id(n), keep });
    VmOp::Restore {
        vm: vm(1),
        backup: BackupId::new(UnixMillis(1), [0; 10]),
        door: "age1pq1".into(),
        define: Define {
            volumes: new.to_vec(),
            undo: exists,
            drop: if exists { old.to_vec() } else { Vec::new() },
            ..Define::default()
        },
        exists,
    }
}

fn restored(generation: u64) -> Rendered {
    let blank = |n| VolumeOp::CreateBlank {
        id: id(n),
        vm: Some(vm(1)),
        pool: pool(),
        size: GiB(1),
    };
    Rendered {
        volumes: vec![blank(4), blank(5)],
        launch: launch(generation),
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
    resets: u32,
    /// How often its guest was asked to shut down.
    asked: u32,
    /// What the definition turns out to be.
    rendered: Rendered,
    /// Whether what was stored is a backup.
    backup: Option<bool>,
    /// The program that read the disks has answered, and its unit is not down yet.
    still_reads: bool,
    filled: bool,
    kept: bool,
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
            resets: 0,
            asked: 0,
            rendered: rendered(1),
            backup: None,
            still_reads: false,
            filled: false,
            kept: false,
        }
    }

    fn errand(&mut self, errand: Errand) {
        match errand {
            Errand::Take => {
                assert!(self.unit.is_down(), "read while the VM writes");
                self.backup = Some(false);
                self.still_reads = true;
            }
            Errand::Check => {
                assert!(self.backup.is_some());
                self.backup = Some(true);
            }
            Errand::GiveUp => self.backup = self.backup.filter(|is_checked| *is_checked),
            Errand::Fill => {
                assert!(self.volumes.contains_key(&id(4)) && self.unit.is_down());
                self.filled = true;
            }
            Errand::Keep => {
                assert_eq!(self.volumes[&id(1)], Some(vm(1)), "not let go of yet");
                self.kept = true;
            }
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
        world.rendered = Rendered {
            volumes: Vec::new(),
            launch: launch(2),
        };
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
                    stop: None,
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
            UnitVerb::Start if std::mem::take(&mut self.still_reads) => {
                return Err(refusal(RefusalKind::Busy));
            }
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
            damage: None,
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
    /// roostd dies before the effect.
    CrashBefore,
    /// The effect happened, and roostd dies before it hears of it.
    CrashAfter,
    /// The effect is refused and changes nothing.
    Refuse,
}

/// Runs the operation to its end. Faults hit the first effects, one each.
fn run(world: &mut World, op: &VmOp, faults: &[Fault]) -> Result<(), Problem> {
    let mut faults = faults.iter().copied();
    let mut saga = VmSaga::resume(op, &[]);
    let mut input = SagaIn::Begin;
    for _ in 0..2_000 {
        let effect = saga.step(world.now, input).expect("one effect at a time");
        if let Effect::Finish(result) = effect {
            assert_eq!(saga.step(world.now, SagaIn::Tick), None);
            return result;
        }
        let fault = faults.next().unwrap_or(Fault::None);
        let answer =
            (fault != Fault::CrashBefore).then(|| perform(world, effect, fault == Fault::Refuse));
        input = match (fault, answer) {
            (Fault::None | Fault::Refuse, Some(answer)) => {
                // Not for this effect.
                assert_eq!(saga.step(world.now, SagaIn::Begin), None);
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
            assert!(facts.len() <= 1);
            SagaIn::Rendered(Ok(world.rendered.clone()))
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
        Effect::Vmm(_) if refuse => SagaIn::VmmReply(Err(BackendError::control_lost())),
        Effect::Vmm(VmmCommand::Reset) => {
            world.resets += 1;
            SagaIn::VmmReply(Ok(Ack::Done))
        }
        Effect::Vmm(VmmCommand::Agent(AgentCommand::ShutdownIfUnused)) => {
            world.asked += 1;
            if world.vmm != Vmm::Stubborn && !world.unit.is_down() {
                world.next = Some((2, ActiveState::Inactive));
            }
            SagaIn::VmmReply(Ok(Ack::Done))
        }
        Effect::Vmm(command) => panic!("{command:?}"),
        Effect::Errand(_) if refuse => SagaIn::Errand(Err(problem())),
        Effect::Errand(errand) => {
            world.errand(errand);
            SagaIn::Errand(Ok(()))
        }
        Effect::Finish(_) => panic!("{effect:?}"),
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
    if let VmOp::Create { define, .. } = &mut op {
        define.volumes.retain(|volume| volume.id != id(2));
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
        define: Some(next_generation()),
    };
    run(&mut world, &start, &[]).unwrap();
    assert_eq!(world.unit, ActiveState::Active);
    assert_eq!(world.applied, Generation(2));
}

#[test]
fn a_start_that_is_refused_is_taken_back() {
    let start = VmOp::Start {
        vm: vm(1),
        define: None,
    };
    let mut world = World::with_vm(Vmm::Good, ActiveState::Failed);
    let refused = [vec![Fault::None; 3], vec![Fault::Refuse]].concat();
    run(&mut world, &start, &refused).unwrap_err();
    assert_eq!((world.starts, world.unit.is_down()), (0, true));
    let expected = [
        ("start", "intent"),
        ("start", "failed"),
        ("start", "rolled back"),
    ];
    assert_eq!(steps(&world), expected);
}

#[test]
fn a_reset_is_one_command() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
    let reset = VmOp::Reset { vm: vm(1) };
    run(&mut world, &reset, &[]).unwrap();
    assert_eq!((world.resets, world.starts), (1, 0));
    let faults = [Fault::None, Fault::Refuse];
    world.journal.clear();
    let problem = run(&mut world, &reset, &faults).unwrap_err();
    assert_eq!(problem.code, ProblemCode::Unavailable);
}

/// A new disk, and a volume that the new definition gives back.
#[test]
fn a_new_definition_gives_back_what_it_does_not_use() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
    world.rendered.volumes = vec![VolumeOp::CreateBlank {
        id: id(4),
        vm: Some(vm(1)),
        pool: pool(),
        size: GiB(1),
    }];
    let define = Define {
        volumes: vec![OwnVolume {
            id: id(4),
            keep: false,
        }],
        drop: vec![OwnVolume {
            id: id(KEPT),
            keep: true,
        }],
        ..Define::default()
    };
    let op = VmOp::Reconfigure { vm: vm(1), define };
    run(&mut world, &op, &[]).unwrap();
    assert_eq!(world.applied, Generation(2));
    assert_eq!(world.volumes[&id(KEPT)], None);
    assert_eq!(world.volumes[&id(4)], Some(vm(1)));
}

/// The host lets go of nothing that belongs to a VM that runs.
#[test]
fn a_failed_change_of_a_running_vm_leaves_its_new_volumes() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
    world.rendered.volumes = vec![VolumeOp::CreateBlank {
        id: id(4),
        vm: Some(vm(1)),
        pool: pool(),
        size: GiB(1),
    }];
    let define = Define {
        volumes: vec![OwnVolume {
            id: id(4),
            keep: false,
        }],
        ..Define::default()
    };
    let op = VmOp::Reconfigure { vm: vm(1), define };
    let faults = |n| [vec![Fault::None; n], vec![Fault::Refuse]].concat();
    let refused = |world: &World| {
        let last = world.journal.last().unwrap();
        last.step == "apply" && matches!(last.state, StepState::Failed(_))
    };
    let problem = (0..20).find_map(|n| {
        let mut world = world.clone();
        let result = run(&mut world, &op, &faults(n));
        refused(&world).then(|| (world, result.unwrap_err()))
    });
    let (world, problem) = problem.unwrap();
    assert!(cleaned_up(&problem), "{problem:?}");
    assert_eq!(world.volumes[&id(4)], Some(vm(1)));
}

#[test]
fn a_vm_is_down_for_no_longer_than_its_disks_are_read() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
    run(&mut world, &backup(true), &[]).unwrap();
    let done = steps(&world)
        .into_iter()
        .filter(|(_, state)| *state == "done");
    let done: Vec<_> = done.map(|(step, _)| step).collect();
    assert_eq!(done, ["stop", "read", "start", "check", "bringup"]);
    assert_eq!(
        (world.unit, world.backup),
        (ActiveState::Active, Some(true))
    );

    let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
    run(&mut world, &backup(false), &[]).unwrap();
    assert_eq!((world.starts, world.backup), (0, Some(true)));
}

/// Its start needs the new launch file, and gives up a volume that the VM does not have any more.
fn backup_and_change() -> VmOp {
    let define = Define {
        drop: vec![OwnVolume {
            id: id(KEPT),
            keep: true,
        }],
        ..next_generation()
    };
    backup_with(true, Some(define))
}

#[test]
fn a_volume_that_does_not_go_keeps_no_vm_down_after_its_backup() {
    let mut seen = 0;
    for effect in 0..60 {
        for hides in [Fault::None, Fault::CrashAfter] {
            let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
            let mut faults = vec![Fault::None; effect];
            faults.extend([Fault::Refuse, Fault::None, hides]);
            let result = run(&mut world, &backup_and_change(), &faults);
            if !steps(&world).contains(&("drop", "failed")) {
                continue;
            }
            seen += 1;
            result.unwrap();
            assert_eq!(
                (world.unit, world.backup, world.applied),
                (ActiveState::Active, Some(true), Generation(2))
            );
        }
    }
    assert!(seen > 0);
}

#[test]
fn the_disks_of_before_are_kept_before_the_vm_lets_go_of_them() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
    world.rendered = restored(2);
    run(&mut world, &restore(true), &[]).unwrap();
    let done = steps(&world)
        .into_iter()
        .filter(|(_, state)| *state == "done");
    let done: Vec<_> = done.map(|(step, _)| step).collect();
    assert_eq!(done, ["image", "volumes", "write", "apply", "keep", "drop"]);
    assert!(world.filled && world.kept);
    // Its data stays, and what was only for the firmware goes.
    assert_eq!(world.volumes[&id(1)], None);
    assert!(!world.volumes.contains_key(&id(2)));
    assert_eq!(world.volumes[&id(KEPT)], Some(vm(1)));
    assert_eq!(world.starts, 0);
}

#[test]
fn operations_survive_storage() {
    for op in [
        create(true),
        delete(),
        backup(true),
        restore(true),
        snapshot(),
        VmOp::SnapshotDelete {
            vm: vm(1),
            name: "checkpoint".parse().unwrap(),
            volumes: vec![id(4)],
        },
        VmOp::SnapshotRestore {
            vm: vm(1),
            name: "checkpoint".parse().unwrap(),
            define: define(),
        },
        VmOp::Reconfigure {
            vm: vm(1),
            define: define(),
        },
        VmOp::Reset { vm: vm(1) },
        stop_idle(),
        VmOp::Autostart {
            vm: vm(1),
            autostart: None,
        },
    ] {
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(serde_json::from_str::<VmOp>(&json).unwrap(), op);
    }
}

#[test]
fn a_guest_that_nobody_uses_is_asked_once_and_keeps_its_power() {
    let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
    run(&mut world, &stop_idle(), &[]).unwrap();
    assert_eq!(
        steps(&world),
        [
            ("ask", "intent"),
            ("ask", "done"),
            ("stop", "intent"),
            ("stop", "done"),
        ]
    );
    assert_eq!((world.unit, world.asked), (ActiveState::Inactive, 1));

    let mut hangs = World::with_vm(Vmm::Stubborn, ActiveState::Active);
    let problem = run(&mut hangs, &stop_idle(), &[]).unwrap_err();
    assert_eq!(problem.code, ProblemCode::Timeout);
    assert!(
        problem.detail.contains("roost vm stop --force"),
        "{problem}"
    );
    assert_eq!((hangs.unit, hangs.asked), (ActiveState::Active, 1));
}

/// Whoever says nothing may go down, and whoever says no does not.
#[test]
fn only_a_guest_that_certainly_goes_on_fails_an_idle_stop() {
    let answer = |answer| {
        let mut saga = VmSaga::resume(&stop_idle(), &[]);
        saga.step(Millis(1), SagaIn::Begin).unwrap();
        saga.step(Millis(1), SagaIn::Journaled).unwrap();
        // Not an answer.
        let event = SagaIn::VmmEvent(VmmEvent::Unknown);
        assert_eq!(saga.step(Millis(1), event), None);
        match saga.step(Millis(1), SagaIn::VmmReply(answer)) {
            Some(Effect::Journal(record)) => (record.step, record.state),
            effect => panic!("{effect:?}"),
        }
    };
    for goes_down in [
        Ok(Ack::Done),
        Err(BackendError::guest_unresponsive("no answer")),
        Err(BackendError::indeterminate("the proxy went away")),
        Err(BackendError::timeout(Phase::Command)),
    ] {
        let expected = ("ask".to_owned(), StepState::Done);
        assert_eq!(answer(goes_down.clone()), expected, "{goes_down:?}");
    }
    for goes_on in [
        BackendError::agent_refused(AgentRefusal::NotAllowed, "not now"),
        BackendError::control_lost(),
        BackendError::refused("not for you"),
    ] {
        let (step, state) = answer(Err(goes_on.clone()));
        assert_eq!(step, "ask");
        assert!(
            matches!(state, StepState::Failed(_)),
            "{goes_on:?}: {state:?}"
        );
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

fn crashed(faults: &[Fault]) -> bool {
    faults
        .iter()
        .any(|fault| matches!(fault, Fault::CrashBefore | Fault::CrashAfter))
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

    /// A roostd that lost the answer asks nobody again: somebody may use the VM by then.
    #[test]
    fn no_fault_makes_an_idle_stop_ask_twice_or_cut_the_power(faults in faults(), vmm in vmm()) {
        let mut world = World::with_vm(vmm, ActiveState::Active);
        let result = run(&mut world, &stop_idle(), &faults);
        prop_assert!(world.asked <= 1);
        // Only the guest itself went down, or nobody did.
        prop_assert!(matches!(world.unit, ActiveState::Active | ActiveState::Inactive));
        if result.is_ok() {
            prop_assert_eq!((world.unit, world.asked), (ActiveState::Inactive, 1));
        }
    }

    /// Neither a refusal nor a crash is a reason to end a VM that was fine before.
    #[test]
    fn a_start_leaves_a_vm_that_runs_alone(faults in faults(), up: bool) {
        let unit = if up { ActiveState::Active } else { ActiveState::Activating };
        let mut world = World::with_vm(Vmm::Good, unit);
        world.next = (!up).then_some((2, ActiveState::Active));
        let start = VmOp::Start { vm: vm(1), define: None };
        let result = run(&mut world, &start, &faults);
        prop_assert_eq!(world.starts, 0);
        prop_assert!(!up || world.unit == ActiveState::Active, "{:?}", result);
    }

    #[test]
    fn a_restart_ends_with_the_new_generation(faults in faults()) {
        let mut world = World::with_vm(Vmm::Good, ActiveState::Active);
        let op = VmOp::Restart {
            vm: vm(1),
            graceful: Millis(1_000),
            define: Some(next_generation()),
        };
        if run(&mut world, &op, &faults).is_ok() {
            assert_eq!(world.unit, ActiveState::Active);
            assert_eq!(world.applied, Generation(2));
            assert!(world.starts >= 1);
        }
        assert_eq!(world.volumes.len(), 4);
    }

    /// Whatever goes wrong, the VM keeps its account, its volumes and a generation that works.
    #[test]
    fn a_failed_reconfigure_takes_back_only_what_is_new(faults in faults()) {
        let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
        world.rendered.volumes = vec![VolumeOp::CreateBlank {
            id: id(4), vm: Some(vm(1)), pool: pool(), size: GiB(1),
        }];
        let define = Define {
            volumes: vec![OwnVolume { id: id(4), keep: false }],
            undo: true,
            ..Define::default()
        };
        let op = VmOp::Reconfigure { vm: vm(1), define };
        match run(&mut world, &op, &faults) {
            Ok(()) => assert_eq!((world.applied, world.volumes.len()), (Generation(2), 5)),
            Err(problem) if cleaned_up(&problem) && !crashed(&faults) => {
                assert_eq!((world.applied, world.volumes.len()), (Generation(1), 4));
            }
            // After a crash nobody knows whether the launch file is in use.
            Err(_) => assert!(world.applied == Generation(1) || world.volumes.len() == 5),
        }
        assert!(world.account);
        assert_eq!(world.starts, 0);
    }

    #[test]
    fn a_vm_that_ran_runs_again_however_its_backup_goes(
        faults in faults(),
        vmm in vmm(),
        changes: bool,
    ) {
        let mut world = World::with_vm(vmm, ActiveState::Active);
        let op = if changes { backup_and_change() } else { backup(true) };
        let result = run(&mut world, &op, &faults);
        let failed = |step: &str| steps(&world).contains(&(step, "failed"));
        let expected = match &result {
            Ok(()) => Some(true),
            // Checked, and then the VM did not come up.
            Err(_) if failed("bringup") => Some(true),
            Err(problem) if !cleaned_up(problem) => world.backup,
            Err(_) if failed("start") => Some(false),
            // It was good before a crash hid that, and then it could not be looked at again.
            Err(_) if crashed(&faults) && world.backup == Some(true) => Some(true),
            Err(_) => None,
        };
        prop_assert_eq!(world.backup, expected, "{:?}", steps(&world));
        let starts = ["start", "bringup"].iter().any(|step| failed(step));
        let is_up = !world.unit.is_down();
        let gave_up = result.is_err_and(|problem| !cleaned_up(&problem));
        prop_assert!(is_up || starts || gave_up || vmm == Vmm::Broken, "{:?}", steps(&world));
        prop_assert_eq!(world.volumes.len(), 4);
    }

    #[test]
    fn a_failed_restore_leaves_no_vm(faults in faults()) {
        let mut world = World::new(Vmm::Good);
        world.rendered = restored(1);
        match run(&mut world, &restore(false), &faults) {
            Ok(()) => assert!(world.filled && world.applied == Generation(1)),
            Err(problem) if cleaned_up(&problem) => assert!(world.has_no_vm(), "{problem:?}"),
            Err(_) => {}
        }
        assert_eq!(world.starts, 0);
    }

    /// Until the VM has its new disks for sure, it has the old ones.
    #[test]
    fn a_failed_restore_leaves_the_disks_of_before(faults in faults()) {
        let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
        world.rendered = restored(2);
        let result = run(&mut world, &restore(true), &faults);
        if world.volumes.get(&id(1)) != Some(&Some(vm(1))) {
            assert!(world.kept && world.filled && world.applied == Generation(2));
        }
        if result.is_ok() {
            assert!(world.kept && world.filled && world.applied == Generation(2));
        }
        assert!(world.volumes.contains_key(&id(1)));
        // After a crash nobody knows whether the VM has the new disks already.
        if !crashed(&faults) && world.applied == Generation(1)
            && result.is_err_and(|problem| cleaned_up(&problem))
        {
            assert_eq!(world.volumes.len(), 4);
        }
        assert!(world.account);
    }

    #[test]
    fn a_failed_clone_leaves_only_the_original(faults in faults()) {
        let mut world = World::new(Vmm::Good);
        world.volumes.remove(&id(KEPT));
        let copy = VolumeOp::Copy { from: id(SOURCE), id: id(1), vm: vm(1), pool: pool() };
        world.rendered.volumes = vec![copy];
        let op = VmOp::Clone {
            vm: vm(1),
            source: vm(SOURCE),
            define: Define {
                volumes: vec![OwnVolume { id: id(1), keep: false }],
                ..Define::default()
            },
            start: false,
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

fn snapshot() -> VmOp {
    VmOp::SnapshotCreate {
        vm: vm(1),
        name: "checkpoint".parse().unwrap(),
        copies: [1, 2]
            .map(|n| crate::SnapshotCopy {
                from: id(n),
                id: id(n + 3),
                pool: pool(),
            })
            .into(),
    }
}

#[test]
fn snapshot_copies_are_detached_after_lost_replies() {
    for lost in 0..12 {
        let mut world = World::with_vm(Vmm::Good, ActiveState::Inactive);
        let mut faults = vec![Fault::None; lost];
        faults.push(Fault::CrashAfter);
        run(&mut world, &snapshot(), &faults).unwrap();
        assert_eq!(world.volumes[&id(1)], Some(vm(1)));
        assert_eq!(world.volumes[&id(2)], Some(vm(1)));
        assert_eq!(world.volumes[&id(4)], None);
        assert_eq!(world.volumes[&id(5)], None);
        assert_eq!(world.starts, 0);
    }
}
