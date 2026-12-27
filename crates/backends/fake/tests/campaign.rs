#![allow(clippy::unwrap_used)]

//! Made-up stories, each checked against the reference model.

mod common;

use berth_backend_fake::Mood;
use berth_caps::Relaxation;
use berth_translate::campaign::{Act, Campaign};
use berth_types::{ExecRequest, GiB, GuestMetadata, Millis, UnixMillis, VmId};
use berth_vmm_proto::{
    AgentCommand, CmdId, RunClass, StopCause, StopCauseKind, StopMode, StreamId, StreamKind,
    VmmCommand, VmmEvent,
    model::{FaultClass, GuestAction},
};
use proptest::{collection::vec, prelude::*, sample::select};

fn commands() -> impl Strategy<Value = VmmCommand> {
    let open = |kind| VmmCommand::OpenStream {
        stream: StreamId(0),
        kind,
    };
    let exec = ExecRequest {
        argv: vec!["true".into()],
        env: Default::default(),
        cwd: None,
        user: None,
        pty: None,
    };
    let metadata = GuestMetadata {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        name: "web".parse().unwrap(),
        hostname: None,
        ssh_authorized_keys: Vec::new(),
        user: None,
    };
    let grow = |size| VmmCommand::GrowDisk {
        disk: common::disk(),
        size: GiB(size),
    };
    select(vec![
        // A size of one would cut off what another one added.
        grow(1 << 40),
        grow(1 << 41),
        VmmCommand::Bringup,
        VmmCommand::Bringup,
        VmmCommand::Probe,
        VmmCommand::Pause,
        VmmCommand::Resume,
        VmmCommand::Reset,
        VmmCommand::Stop(StopMode::Acpi),
        VmmCommand::Stop(StopMode::Quit),
        open(StreamKind::Serial {
            port: 0,
            replay: 100,
        }),
        open(StreamKind::Exec(exec)),
        open(StreamKind::Connect { port: 22 }),
        VmmCommand::CloseStream {
            stream: StreamId(0),
        },
        VmmCommand::QueryStats,
        VmmCommand::Cancel { cmd: CmdId(0) },
        VmmCommand::Agent(AgentCommand::Shutdown { reboot: false }),
        VmmCommand::Agent(AgentCommand::Report),
        VmmCommand::Agent(AgentCommand::SetMetadata(metadata)),
    ])
}

fn acts(faults: Vec<FaultClass>) -> impl Strategy<Value = Vec<Act>> {
    let guest = select(vec![
        GuestAction::Poweroff,
        GuestAction::Reboot,
        GuestAction::Panic,
        GuestAction::Hang,
    ]);
    let act = prop_oneof![
        8 => commands().prop_map(Act::Command),
        1 => Just(Act::Repeat),
        1 => guest.prop_map(Act::Guest),
        1 => select(faults).prop_map(Act::Fault),
        1 => Just(Act::Reconnect),
        6 => (0u64..3000).prop_map(|time| Act::Wait(Millis(time))),
        1 => Just(Act::Wait(Millis(20_000))),
    ];
    vec(act, 0..25)
}

proptest! {
    #[test]
    fn an_obedient_vmm_is_told_right(
        acts in acts(vec![FaultClass::KillVmm, FaultClass::KillController]),
    ) {
        let campaign = Campaign::new(common::machine(Mood::Nominal), &common::report());
        if let Err(failure) = campaign.run(&acts) {
            prop_assert!(false, "{}", failure);
        }
    }

    #[test]
    fn a_nasty_vmm_is_told_right(
        seed in any::<u64>(),
        acts in acts(vec![
            FaultClass::KillVmm,
            FaultClass::KillController,
            FaultClass::ControlDrop,
        ]),
    ) {
        let mut report = common::report();
        report.relaxations.insert(Relaxation::UnheardExit);
        let machine = common::machine(Mood::Adversarial { seed });
        if let Err(failure) = Campaign::new(machine, &report).run(&acts) {
            prop_assert!(false, "{}", failure);
        }
    }
}

#[test]
fn a_guest_panics_while_two_quits_race_after_control_was_lost() {
    let mut report = common::report();
    report.relaxations.insert(Relaxation::UnheardExit);
    let machine = common::machine(Mood::Adversarial {
        seed: 7_882_811_769_122_985_029,
    });
    let log = Campaign::new(machine, &report)
        .run(&[
            Act::Command(VmmCommand::Bringup),
            Act::Wait(Millis(215)),
            Act::Fault(FaultClass::ControlDrop),
            Act::Command(VmmCommand::Stop(StopMode::Quit)),
            Act::Command(VmmCommand::Stop(StopMode::Quit)),
            Act::Guest(GuestAction::Panic),
            Act::Command(VmmCommand::Bringup),
            Act::Command(VmmCommand::Agent(AgentCommand::Shutdown { reboot: false })),
            Act::Wait(Millis(0)),
        ])
        .unwrap();
    assert!(log.iter().any(|(_, _, event)| matches!(
        event,
        VmmEvent::Exited {
            cause: StopCause::Indistinguishable(_)
        }
    )));
}

fn events(acts: &[Act]) -> Vec<VmmEvent> {
    let campaign = Campaign::new(common::machine(Mood::Nominal), &common::report());
    let log = campaign.run(acts).unwrap();
    log.into_iter().map(|(_, _, event)| event).collect()
}

fn end(acts: &[Act]) -> StopCause {
    let mut events = events(acts).into_iter();
    let cause = events.find_map(|event| match event {
        VmmEvent::Exited { cause } => Some(cause),
        _ => None,
    });
    cause.expect("the VMM did not end")
}

#[test]
fn a_life_from_bringup_to_shutdown() {
    let events = events(&[
        Act::Command(VmmCommand::Bringup),
        Act::Command(VmmCommand::Stop(StopMode::Acpi)),
    ]);
    let classes: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            VmmEvent::Observed(observed) => Some(observed.run.class()),
            VmmEvent::State(run) => Some(run.class()),
            VmmEvent::Exited { .. } => Some(RunClass::Exited),
            _ => None,
        })
        .collect();
    assert_eq!(
        classes,
        [
            RunClass::Created,
            RunClass::Running,
            RunClass::Stopping,
            RunClass::Exited
        ]
    );
}

#[test]
fn every_end_is_explained() {
    let boot = Act::Command(VmmCommand::Bringup);
    for (act, kind) in [
        (
            Act::Command(VmmCommand::Stop(StopMode::Acpi)),
            StopCauseKind::GuestPoweroff,
        ),
        (
            Act::Command(VmmCommand::Stop(StopMode::Quit)),
            StopCauseKind::HostRequested,
        ),
        (Act::Guest(GuestAction::Panic), StopCauseKind::GuestPanic),
        (Act::Fault(FaultClass::KillVmm), StopCauseKind::Killed),
    ] {
        assert_eq!(end(&[boot.clone(), act]).kind(), kind);
    }
}

#[test]
fn a_guest_that_hangs_ignores_its_power_button() {
    let log = events(&[
        Act::Command(VmmCommand::Bringup),
        Act::Guest(GuestAction::Hang),
        Act::Command(VmmCommand::Stop(StopMode::Acpi)),
        Act::Command(VmmCommand::Probe),
    ]);
    let last = log.iter().rev().find_map(|event| match event {
        VmmEvent::Observed(observed) => Some(observed.run.class()),
        _ => None,
    });
    assert_eq!(last, Some(RunClass::Stopping));
}
