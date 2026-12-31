#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use proptest::{collection::vec, prelude::*, sample::select};
use roost_caps::{Cap, CapReport, Limits, Relaxation};
use roost_types::{Epoch, Incarnation, MiB, UnixMillis};
use roost_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, ErrorKind, NativeError, Observed, PauseReason, Phase,
    PortEvent, Retry, RunClass, RunState, StopCause, StopCauseKind, StopMode, StreamId, StreamKind,
    VmmCommand, VmmEvent,
    model::{Checker, FaultClass, GuestAction, Input, Observation, Violation, validate},
};

#[derive(Clone, Debug)]
enum Step {
    In(Input),
    See(Observation),
}

fn send(id: u64, command: VmmCommand) -> Step {
    Step::In(Input::Cmd(CmdId(id), command))
}

fn guest(action: GuestAction) -> Step {
    Step::In(Input::Guest(action))
}

fn fault(fault: FaultClass) -> Step {
    Step::In(Input::Fault(fault))
}

fn event(event: VmmEvent) -> Step {
    Step::See(Observation::Event(event))
}

fn ack(id: u64, ack: Ack) -> Step {
    Step::See(Observation::Reply(CmdId(id), Ok(ack)))
}

fn fails(id: u64, error: BackendError) -> Step {
    Step::See(Observation::Reply(CmdId(id), Err(error)))
}

fn state(run: RunState) -> Step {
    event(VmmEvent::State(run))
}

fn observed(run: RunState) -> Step {
    event(VmmEvent::Observed(Observed::new(
        run,
        Incarnation::new(UnixMillis(1), [1; 10]),
    )))
}

fn exited(cause: StopCause) -> Step {
    event(VmmEvent::Exited { cause })
}

fn paused() -> RunState {
    RunState::Paused {
        reason: PauseReason::User,
    }
}

fn stopping(mode: StopMode) -> RunState {
    RunState::Stopping { mode }
}

fn serial(stream: u32) -> VmmCommand {
    VmmCommand::OpenStream {
        stream: StreamId(stream),
        kind: StreamKind::Serial { port: 0, replay: 0 },
    }
}

fn caps() -> CapReport {
    let limits = Limits {
        max_vcpus: 8,
        max_memory: MiB(4096),
        max_disks: 16,
        max_nics: 1,
    };
    let caps = [
        Cap::Pause,
        Cap::Reset,
        Cap::AcpiShutdown,
        Cap::SerialConsole,
        Cap::VsockChannel,
        Cap::GuestPanicEvent,
    ];
    CapReport::new(caps.into(), limits)
}

fn play(report: &CapReport, steps: &[Step]) -> Result<Checker, (usize, Violation)> {
    let mut checker = Checker::new(report);
    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::In(input) => checker.input(input),
            Step::See(observation) => checker
                .observe(observation)
                .map_err(|violation| (index, violation))?,
        }
        assert!((1..=Checker::MAX_CANDIDATES).contains(&checker.candidates().len()));
    }
    Ok(checker)
}

/// Up to a running guest whose controller knows everything.
fn booted() -> Vec<Step> {
    vec![
        Step::In(Input::Reconnect),
        observed(RunState::Created),
        send(1, VmmCommand::Bringup),
        ack(1, Ack::BroughtUp),
        state(RunState::Running),
    ]
}

fn after_boot(steps: impl IntoIterator<Item = Step>) -> Vec<Step> {
    booted().into_iter().chain(steps).collect()
}

fn passes(report: &CapReport, steps: impl IntoIterator<Item = Step>) {
    let steps = after_boot(steps);
    play(report, &steps).unwrap().settle().unwrap();
}

/// The last step is the only one that breaks a rule.
fn rejects(report: &CapReport, steps: impl IntoIterator<Item = Step>) {
    let steps = after_boot(steps);
    let (index, violation) = play(report, &steps).unwrap_err();
    assert_eq!(index, steps.len() - 1, "{violation}");
    assert!(
        matches!(violation, Violation::Rejected { .. }),
        "{violation}"
    );
}

fn owes(steps: impl IntoIterator<Item = Step>) {
    let steps = after_boot(steps);
    let settled = play(&caps(), &steps).unwrap().settle();
    assert!(
        matches!(settled, Err(Violation::Undischarged { .. })),
        "{settled:?} after {steps:?}"
    );
}

#[test]
fn nobody_uses_the_ports_of_a_vm_that_has_ended() {
    let used = || event(VmmEvent::Ports(PortEvent::Used));
    passes(
        &caps(),
        [event(VmmEvent::Ports(PortEvent::Watched)), used()],
    );
    let ended = [
        guest(GuestAction::Poweroff),
        exited(StopCause::GuestPoweroff),
    ];
    rejects(&caps(), ended.into_iter().chain([used()]));
}

#[test]
fn an_ordinary_life() {
    passes(
        &caps(),
        [
            send(2, VmmCommand::Pause),
            ack(2, Ack::Done),
            state(paused()),
            send(3, VmmCommand::Pause),
            ack(3, Ack::NoChange),
            send(4, VmmCommand::Resume),
            state(RunState::Running),
            ack(4, Ack::Done),
            send(5, serial(1)),
            ack(5, Ack::Stream(StreamId(1))),
            send(6, VmmCommand::Probe),
            observed(RunState::Running),
            ack(6, Ack::Done),
            send(7, VmmCommand::Stop(StopMode::Acpi)),
            ack(7, Ack::Done),
            state(stopping(StopMode::Acpi)),
            event(VmmEvent::StreamClosed {
                stream: StreamId(1),
                reason: CloseReason::PeerClosed,
            }),
            exited(StopCause::GuestPoweroff),
            send(8, VmmCommand::Stop(StopMode::Quit)),
            ack(8, Ack::NoChange),
        ],
    );
}

#[test]
fn every_kind_of_end_has_its_cause() {
    let killed = || StopCause::Killed { signal: 9 };
    for (action, causes) in [
        (guest(GuestAction::Poweroff), vec![StopCause::GuestPoweroff]),
        (
            guest(GuestAction::Panic),
            vec![StopCause::GuestPanic { info: None }],
        ),
        (fault(FaultClass::KillVmm), vec![killed()]),
    ] {
        for cause in [
            StopCause::GuestPoweroff,
            StopCause::GuestReset,
            StopCause::GuestPanic { info: None },
            StopCause::OomKilled,
            StopCause::Unknown,
            killed(),
        ] {
            let steps = [action.clone(), exited(cause.clone())];
            if causes.contains(&cause) {
                passes(&caps(), steps);
            } else {
                rejects(&caps(), steps);
            }
        }
    }
}

#[test]
fn a_panic_that_the_vmm_does_not_report_must_not_be_guessed() {
    let mut report = caps();
    report.caps.remove(&Cap::GuestPanicEvent);
    report.relaxations = [Relaxation::PanicIndistinguishable].into();
    let either = [StopCauseKind::GuestPanic, StopCauseKind::GuestReset];
    let honest = StopCause::Indistinguishable(either.into());
    passes(&report, [guest(GuestAction::Panic), exited(honest)]);
    passes(&report, [guest(GuestAction::Panic)]);
    let guess = StopCause::GuestPanic { info: None };
    rejects(&report, [guest(GuestAction::Panic), exited(guess)]);
}

#[test]
fn an_exit_that_nobody_heard_may_stay_unexplained() {
    let mut report = caps();
    let vague = |kind| StopCause::Indistinguishable([kind, StopCauseKind::GuestReset].into());
    let lost = event(VmmEvent::ControlLost {
        reason: CloseReason::PeerClosed,
    });
    let end = |kind| {
        [
            guest(GuestAction::Poweroff),
            lost.clone(),
            exited(vague(kind)),
        ]
    };
    rejects(&report, end(StopCauseKind::GuestPoweroff));
    report.relaxations = [Relaxation::UnheardExit].into();
    passes(&report, end(StopCauseKind::GuestPoweroff));
    rejects(&report, end(StopCauseKind::GuestPanic));
    rejects(
        &report,
        [
            guest(GuestAction::Poweroff),
            exited(vague(StopCauseKind::GuestPoweroff)),
        ],
    );
}

#[test]
fn a_guest_may_act_before_or_after_a_command() {
    let race = || [guest(GuestAction::Poweroff), send(2, VmmCommand::Pause)];
    let gone = BackendError::vmm_exited(Default::default());
    passes(
        &caps(),
        race()
            .into_iter()
            .chain([exited(StopCause::GuestPoweroff), fails(2, gone)]),
    );
    passes(
        &caps(),
        race().into_iter().chain([
            ack(2, Ack::Done),
            state(paused()),
            send(3, VmmCommand::Resume),
            state(RunState::Running),
            ack(3, Ack::Done),
            exited(StopCause::GuestPoweroff),
        ]),
    );
    // A guest cannot power off while it is paused.
    rejects(
        &caps(),
        race().into_iter().chain([
            ack(2, Ack::Done),
            state(paused()),
            exited(StopCause::GuestPoweroff),
        ]),
    );
}

#[test]
fn quitting_races_with_the_guest() {
    let race = || {
        [
            guest(GuestAction::Poweroff),
            send(2, VmmCommand::Stop(StopMode::Quit)),
            ack(2, Ack::Done),
        ]
    };
    let quit = StopCause::HostRequested {
        mode: StopMode::Quit,
    };
    for cause in [StopCause::GuestPoweroff, quit] {
        passes(&caps(), race().into_iter().chain([exited(cause)]));
    }
    passes(
        &caps(),
        race().into_iter().chain([
            state(stopping(StopMode::Quit)),
            send(3, VmmCommand::Stop(StopMode::Quit)),
            ack(3, Ack::NoChange),
            exited(StopCause::GuestPoweroff),
        ]),
    );
}

#[test]
fn a_quit_that_alone_explains_the_exit_must_have_taken_effect() {
    let quit = StopCause::HostRequested {
        mode: StopMode::Quit,
    };
    rejects(
        &caps(),
        [
            send(2, VmmCommand::Stop(StopMode::Quit)),
            exited(quit),
            ack(2, Ack::NoChange),
        ],
    );
}

#[test]
fn a_command_that_timed_out_may_still_happen() {
    let timeout = || {
        [
            send(2, VmmCommand::Pause),
            fails(2, BackendError::timeout(Phase::Command)),
        ]
    };
    passes(&caps(), timeout());
    passes(&caps(), timeout().into_iter().chain([state(paused())]));
    rejects(
        &caps(),
        timeout()
            .into_iter()
            .chain([state(paused()), state(RunState::Running)]),
    );
}

#[test]
fn control_lost_hides_the_state_until_the_next_observation() {
    let lost = || {
        event(VmmEvent::ControlLost {
            reason: CloseReason::PeerClosed,
        })
    };
    owes([lost()]);
    passes(&caps(), [lost(), observed(RunState::Running)]);
    passes(
        &caps(),
        [
            fault(FaultClass::ControlDrop),
            lost(),
            send(2, VmmCommand::Pause),
            fails(2, BackendError::control_lost()),
            observed(RunState::Running),
        ],
    );
    // The effect was seen by nobody, and the command says so.
    passes(
        &caps(),
        [
            send(2, VmmCommand::Pause),
            lost(),
            fails(2, BackendError::indeterminate("?")),
            observed(paused()),
        ],
    );
    let poweroff = || [guest(GuestAction::Poweroff), lost()].into_iter();
    passes(
        &caps(),
        poweroff().chain([exited(StopCause::GuestPoweroff)]),
    );
    rejects(&caps(), poweroff().chain([exited(StopCause::GuestReset)]));
    rejects(&caps(), [lost(), observed(paused())]);
    rejects(&caps(), [lost(), state(RunState::Running)]);
    rejects(&caps(), [lost(), exited(StopCause::GuestPoweroff)]);
    rejects(&caps(), [lost(), lost()]);
}

#[test]
fn a_new_controller_starts_with_an_observation() {
    let restart = || {
        [
            fault(FaultClass::KillController),
            Step::In(Input::Reconnect),
        ]
    };
    owes(restart());
    rejects(&caps(), restart().into_iter().chain([state(paused())]));
    // The old controller's command may have happened, and nobody learns its reply.
    let unanswered = || [send(2, VmmCommand::Pause)].into_iter().chain(restart());
    passes(&caps(), unanswered().chain([observed(paused())]));
    passes(&caps(), unanswered().chain([observed(RunState::Running)]));
    rejects(&caps(), unanswered().chain([observed(RunState::Created)]));
    // An exit that nobody heard about is part of the observation.
    let cause = StopCause::Killed { signal: 9 };
    passes(
        &caps(),
        [fault(FaultClass::KillVmm)]
            .into_iter()
            .chain(restart())
            .chain([observed(RunState::Exited { cause })]),
    );
}

#[test]
fn a_repeated_command_gets_its_old_reply() {
    let pause = || {
        [
            send(2, VmmCommand::Pause),
            ack(2, Ack::Done),
            state(paused()),
            send(2, VmmCommand::Pause),
        ]
    };
    owes(pause());
    passes(&caps(), pause().into_iter().chain([ack(2, Ack::Done)]));
    rejects(&caps(), pause().into_iter().chain([ack(2, Ack::NoChange)]));
    let misuse = || {
        pause()
            .into_iter()
            .take(3)
            .chain([send(2, VmmCommand::Resume)])
    };
    owes(misuse());
    passes(
        &caps(),
        misuse().chain([fails(2, BackendError::refused("reused"))]),
    );
    rejects(&caps(), misuse().chain([ack(2, Ack::Done)]));
}

#[test]
fn everything_expected_must_come() {
    owes([send(2, VmmCommand::Pause)]);
    owes([send(2, VmmCommand::Pause), ack(2, Ack::Done)]);
    owes([send(2, VmmCommand::Pause), state(paused())]);
    owes([send(2, VmmCommand::Probe), observed(RunState::Running)]);
    owes([guest(GuestAction::Poweroff)]);
    owes([fault(FaultClass::KillVmm)]);
    owes([
        send(2, VmmCommand::Stop(StopMode::Quit)),
        ack(2, Ack::Done),
        state(stopping(StopMode::Quit)),
    ]);
    // The guest may ignore the power button, but nobody ignores these.
    passes(
        &caps(),
        [
            send(2, VmmCommand::Stop(StopMode::Acpi)),
            ack(2, Ack::Done),
            state(stopping(StopMode::Acpi)),
        ],
    );
}

#[test]
fn dishonest_replies_are_rejected() {
    let running = [RunClass::Running].into();
    let wrong_place = BackendError::conflict(RunClass::Running, BTreeSet::from([RunClass::Paused]));
    let unexplained = BackendError {
        kind: ErrorKind::Native,
        native: None,
        ..BackendError::indeterminate("?")
    };
    let hasty = BackendError {
        retry: Retry::Safe,
        ..BackendError::indeterminate("?")
    };
    for error in [
        BackendError::unsupported(Cap::Pause),
        BackendError::unsupported(Cap::Reset),
        BackendError::conflict(RunClass::Paused, running),
        wrong_place,
        BackendError::busy(CmdId(1)),
        BackendError::exhausted("commands"),
        BackendError::control_lost(),
        BackendError::vmm_exited(Default::default()),
        BackendError::guest_unresponsive("?"),
        BackendError::refused("?"),
        BackendError::protocol("?"),
        BackendError::bug("?"),
        unexplained,
        hasty,
    ] {
        rejects(&caps(), [send(2, VmmCommand::Pause), fails(2, error)]);
    }
    for reply in [
        Ack::NoChange,
        Ack::BroughtUp,
        Ack::Stats(Default::default()),
        Ack::Unknown,
    ] {
        rejects(&caps(), [send(2, VmmCommand::Pause), ack(2, reply)]);
    }
    for honest in [
        BackendError::indeterminate("?"),
        BackendError::native(NativeError {
            system: "qmp".into(),
            class: "GenericError".into(),
            description: "?".into(),
        }),
    ] {
        passes(&caps(), [send(2, VmmCommand::Pause), fails(2, honest)]);
    }
}

#[test]
fn capabilities_are_neither_hidden_nor_invented() {
    let mut report = caps();
    report.caps.remove(&Cap::Pause);
    let pause = || send(2, VmmCommand::Pause);
    passes(
        &report,
        [pause(), fails(2, BackendError::unsupported(Cap::Pause))],
    );
    rejects(&report, [pause(), ack(2, Ack::Done)]);
    let mut inflated = Observed::new(RunState::Running, Incarnation::new(UnixMillis(1), [1; 10]));
    inflated.caps = [Cap::Pause].into();
    rejects(&report, [event(VmmEvent::Observed(inflated))]);
}

#[test]
fn unprovoked_observations_are_rejected() {
    for observation in [
        ack(9, Ack::Done),
        ack(1, Ack::BroughtUp),
        state(paused()),
        observed(paused()),
        observed(RunState::Unknown),
        exited(StopCause::GuestPoweroff),
        event(VmmEvent::StreamClosed {
            stream: StreamId(3),
            reason: CloseReason::PeerClosed,
        }),
    ] {
        rejects(&caps(), [observation]);
    }
    let before = [Step::In(Input::Reconnect), state(RunState::Created)];
    assert!(play(&caps(), &before).is_err());
}

#[test]
fn commands_wait_for_each_other() {
    let both = || {
        [
            send(2, VmmCommand::Pause),
            send(3, VmmCommand::Reset),
            fails(3, BackendError::busy(CmdId(2))),
        ]
    };
    passes(
        &caps(),
        both()
            .into_iter()
            .chain([ack(2, Ack::Done), state(paused())]),
    );
    rejects(
        &caps(),
        [
            send(2, VmmCommand::Probe),
            send(3, VmmCommand::Reset),
            fails(3, BackendError::busy(CmdId(2))),
        ],
    );
}

fn log(entries: &[(u64, u64, VmmEvent)]) -> Vec<(Epoch, u64, VmmEvent)> {
    entries
        .iter()
        .map(|(epoch, seq, event)| (Epoch(*epoch), *seq, event.clone()))
        .collect()
}

#[test]
fn logs_are_validated() {
    let look = |run| {
        let Step::See(Observation::Event(event)) = observed(run) else {
            unreachable!()
        };
        event
    };
    let end = || StopCause::GuestPoweroff;
    let gone = || look(RunState::Exited { cause: end() });
    let run = |run| VmmEvent::State(run);
    let exit = || VmmEvent::Exited { cause: end() };
    let lost = || VmmEvent::ControlLost {
        reason: CloseReason::PeerClosed,
    };
    let created = || look(RunState::Created);
    let running = || look(RunState::Running);

    for good in [
        vec![],
        vec![
            (4, 1, created()),
            (4, 2, run(RunState::Running)),
            (4, 3, exit()),
        ],
        vec![(1, 1, created()), (2, 1, running()), (5, 1, gone())],
        vec![(1, 1, created()), (1, 2, lost()), (1, 3, running())],
        vec![(1, 1, created()), (1, 2, lost()), (1, 3, exit())],
        vec![(1, 1, created()), (1, 2, exit()), (2, 1, gone())],
        vec![(1, 1, look(RunState::Unknown)), (1, 2, created())],
    ] {
        assert_eq!(validate(&log(&good)), Ok(()), "{good:?}");
    }
    for (at, bad) in [
        (0, vec![(1, 2, created())]),
        (0, vec![(1, 1, run(RunState::Running))]),
        (0, vec![(1, 1, exit())]),
        (1, vec![(1, 1, created()), (1, 3, running())]),
        (1, vec![(1, 1, created()), (1, 1, running())]),
        (1, vec![(2, 1, created()), (1, 1, running())]),
        (1, vec![(1, 1, created()), (2, 1, run(RunState::Running))]),
        (
            2,
            vec![(1, 1, created()), (1, 2, lost()), (1, 3, run(paused()))],
        ),
        (2, vec![(1, 1, created()), (1, 2, lost()), (1, 3, lost())]),
        (2, vec![(1, 1, created()), (1, 2, exit()), (1, 3, exit())]),
        (
            2,
            vec![(1, 1, created()), (1, 2, exit()), (1, 3, running())],
        ),
        (
            2,
            vec![(1, 1, created()), (1, 2, exit()), (2, 1, running())],
        ),
    ] {
        let result = validate(&log(&bad));
        assert!(
            matches!(result, Err(Violation::Log { index, .. }) if index == at),
            "{result:?} for {bad:?}"
        );
    }
}

fn any_step() -> impl Strategy<Value = Step> {
    let commands = select(vec![
        VmmCommand::Bringup,
        VmmCommand::Probe,
        VmmCommand::Pause,
        VmmCommand::Resume,
        VmmCommand::Reset,
        VmmCommand::Stop(StopMode::Acpi),
        VmmCommand::Stop(StopMode::Quit),
        serial(1),
        VmmCommand::QueryStats,
    ]);
    let actions = select(vec![
        GuestAction::Poweroff,
        GuestAction::Reboot,
        GuestAction::Panic,
        GuestAction::Hang,
    ]);
    let faults = select(vec![
        FaultClass::KillVmm,
        FaultClass::ControlDrop,
        FaultClass::KillController,
    ]);
    let replies = select(vec![
        Ok(Ack::Done),
        Ok(Ack::NoChange),
        Ok(Ack::BroughtUp),
        Err(BackendError::timeout(Phase::Command)),
        Err(BackendError::control_lost()),
    ]);
    let runs = select(vec![
        RunState::Created,
        RunState::Running,
        paused(),
        stopping(StopMode::Acpi),
        RunState::Exited {
            cause: StopCause::GuestPoweroff,
        },
        RunState::Unknown,
    ]);
    prop_oneof![
        (0u64..8, commands).prop_map(|(id, command)| send(id, command)),
        actions.prop_map(guest),
        faults.prop_map(fault),
        Just(Step::In(Input::Reconnect)),
        (0u64..8, replies)
            .prop_map(|(id, result)| Step::See(Observation::Reply(CmdId(id), result))),
        runs.clone().prop_map(state),
        runs.prop_map(observed),
        Just(exited(StopCause::GuestPoweroff)),
        Just(event(VmmEvent::ControlLost {
            reason: CloseReason::PeerClosed
        })),
    ]
}

proptest! {
    #[test]
    fn the_checker_survives_any_story(steps in vec(any_step(), 0..60)) {
        let mut checker = Checker::new(&caps());
        for step in &steps {
            match step {
                Step::In(input) => checker.input(input),
                // After a violation the last explainable state stays.
                Step::See(observation) => drop(checker.observe(observation)),
            }
            prop_assert!((1..=Checker::MAX_CANDIDATES).contains(&checker.candidates().len()));
        }
        let _ = checker.settle();
    }
}
