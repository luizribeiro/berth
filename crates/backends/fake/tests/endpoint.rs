#![allow(clippy::unwrap_used)]

//! The rules of the control socket, one by one.

mod common;

use std::collections::BTreeSet;

use roost_backend_fake::{FakeEndpoint, FakeIn, FakeMachine, FakeOut, Mood};
use roost_translate::{EndpointIn, EndpointOut, FdToken, SessionId};
use roost_types::{GuestReport, Incarnation, Millis, UnixMillis, VmId};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, BackendError, ClientRole, CloseReason, CmdId, ErrorKind,
    ExitInfo, FromBackend, GuestBudget, GuestPolicy, GuestRefusal, GuestRefused, Hint, MAX_PENDING,
    PROTO, Phase, PortEvent, ProtoVersion, Retry, RunClass, StopCause, StopCauseKind, StopMode,
    StreamId, StreamKind, ToBackend, VmmCommand, VmmEvent,
};

use serde_json::json;

type Output = EndpointOut<FakeOut>;

const ROOSTD: SessionId = SessionId(1);
const VMCTL: SessionId = SessionId(2);

/// Either a VMM that answers at once, or none that can be reached.
enum Machine {
    Alive(Box<FakeMachine>),
    Mute(Box<FakeEndpoint>),
}

struct Rig {
    machine: Machine,
    now: Millis,
    ids: u64,
}

impl Rig {
    fn alive() -> Self {
        Self::new(Machine::Alive(Box::new(common::machine(Mood::Nominal))))
    }

    fn mute() -> Self {
        let plan = common::plan(Mood::Nominal);
        Self::new(Machine::Mute(Box::new(common::endpoint(&plan))))
    }

    fn new(machine: Machine) -> Self {
        Self {
            machine,
            now: Millis(0),
            ids: 0,
        }
    }

    fn put(&mut self, input: EndpointIn<'_, FakeIn>) -> Vec<Output> {
        let mut out = Vec::new();
        match &mut self.machine {
            Machine::Alive(machine) => machine.handle(self.now, input, &mut out),
            Machine::Mute(endpoint) => endpoint.handle(self.now, input, &mut out),
        }
        out
    }

    fn poll_timeout(&self) -> Option<Millis> {
        match &self.machine {
            Machine::Alive(machine) => machine.poll_timeout(),
            Machine::Mute(endpoint) => endpoint.poll_timeout(),
        }
    }

    fn wait(&mut self, time: u64) -> Vec<Output> {
        let end = Millis(self.now.0 + time);
        let mut out = Vec::new();
        while let Some(at) = self.poll_timeout().filter(|at| *at <= end) {
            self.now = self.now.max(at);
            out.extend(self.put(EndpointIn::Tick));
        }
        self.now = end;
        out
    }

    fn attach(&mut self, session: SessionId, role: ClientRole) -> Vec<Output> {
        let roles = BTreeSet::from([role]);
        assert_eq!(self.put(EndpointIn::Attached { session, roles }), []);
        let hello = ToBackend::Hello {
            proto: PROTO,
            client: role,
        };
        self.put(EndpointIn::Frame(session, &hello))
    }

    fn command_as(&mut self, session: SessionId, id: u64, cmd: VmmCommand) -> Vec<Output> {
        let message = ToBackend::Cmd {
            id: CmdId(id),
            vm: common::runtime().vm,
            timeout: Some(Millis(1000)),
            cmd,
        };
        self.put(EndpointIn::Frame(session, &message))
    }

    /// From roostd, with a new id.
    fn command(&mut self, cmd: VmmCommand) -> Vec<Output> {
        self.ids += 1;
        self.command_as(ROOSTD, self.ids, cmd)
    }

    fn running() -> Self {
        let mut rig = Self::alive();
        rig.attach(ROOSTD, ClientRole::Controller);
        let booted = rig.command(VmmCommand::Bringup);
        assert_eq!(replies(&booted), [Ok(Ack::BroughtUp)]);
        rig
    }
}

fn frames(out: &[Output]) -> impl Iterator<Item = &FromBackend> {
    out.iter().filter_map(|output| match output {
        EndpointOut::Frame { frame, .. } => Some(&**frame),
        _ => None,
    })
}

fn replies(out: &[Output]) -> Vec<Result<Ack, BackendError>> {
    let acks = frames(out).filter_map(|frame| match frame {
        FromBackend::Ack { result, .. } => Some(result.clone()),
        _ => None,
    });
    acks.collect()
}

fn failure(out: &[Output]) -> BackendError {
    let mut errors = replies(out).into_iter().filter_map(Result::err);
    errors.next().expect("no command failed")
}

fn refused(out: &[Output]) -> bool {
    failure(out).kind == ErrorKind::Refused
}

fn events(out: &[Output]) -> Vec<VmmEvent> {
    let events = frames(out).filter_map(|frame| match frame {
        FromBackend::Event { event, .. } => Some(event.clone()),
        _ => None,
    });
    events.collect()
}

fn observed(out: &[Output]) -> Option<RunClass> {
    events(out).iter().find_map(|event| match event {
        VmmEvent::Observed(observed) => Some(observed.run.class()),
        _ => None,
    })
}

fn turned_away(out: &[Output], session: SessionId) -> bool {
    frames(out).any(|frame| matches!(frame, FromBackend::Closing { .. }))
        && out.contains(&EndpointOut::CloseSession(session))
}

fn serial(stream: u32) -> VmmCommand {
    VmmCommand::OpenStream {
        stream: StreamId(stream),
        kind: StreamKind::Serial { port: 0, replay: 0 },
    }
}

fn policy() -> GuestPolicy {
    GuestPolicy {
        incarnation: common::runtime().incarnation,
        self_enabled: true,
        budget: GuestBudget::default(),
    }
}

#[test]
fn a_client_is_greeted_and_then_told_the_state() {
    let mut rig = Rig::alive();
    let out = rig.attach(ROOSTD, ClientRole::Controller);
    let mut frames = frames(&out);
    let Some(FromBackend::Hello(hello)) = frames.next() else {
        panic!("no hello");
    };
    assert_eq!(hello.incarnation, common::runtime().incarnation);
    let Some(FromBackend::Event { epoch, seq: 1, .. }) = frames.next() else {
        panic!("no first event");
    };
    assert_eq!(epoch.0, common::runtime().epoch.0 + 1);
    assert_eq!(observed(&out), Some(RunClass::Created));

    let second = rig.attach(VMCTL, ClientRole::Vmctl);
    assert_eq!(observed(&second), Some(RunClass::Created));
}

#[test]
fn strangers_are_turned_away() {
    let hello = |client| ToBackend::Hello {
        proto: PROTO,
        client,
    };
    let silent = ToBackend::GuestPolicy(policy());
    for message in [hello(ClientRole::Vmctl), hello(ClientRole::Unknown), silent] {
        let mut rig = Rig::alive();
        rig.put(EndpointIn::Attached {
            session: ROOSTD,
            roles: [ClientRole::Controller].into(),
        });
        let out = rig.put(EndpointIn::Frame(ROOSTD, &message));
        assert!(turned_away(&out, ROOSTD), "{message:?}");
        let ignored = hello(ClientRole::Controller);
        assert_eq!(rig.put(EndpointIn::Frame(ROOSTD, &ignored)), []);
    }
}

#[test]
fn an_endpoint_speaks_only_its_own_version() {
    let ProtoVersion { major, minor } = PROTO;
    let reason = CloseReason::Protocol(format!("this endpoint speaks version {major}.{minor}"));
    let closing = FromBackend::Closing { reason };
    for (major, minor) in [
        (major, minor.wrapping_sub(1)),
        (major, minor + 1),
        (major + 1, minor),
    ] {
        let mut rig = Rig::alive();
        rig.put(EndpointIn::Attached {
            session: ROOSTD,
            roles: [ClientRole::Controller].into(),
        });
        let hello = ToBackend::Hello {
            proto: ProtoVersion { major, minor },
            client: ClientRole::Vmctl,
        };
        let out = rig.put(EndpointIn::Frame(ROOSTD, &hello));
        assert!(turned_away(&out, ROOSTD), "{major}.{minor}");
        assert_eq!(frames(&out).collect::<Vec<_>>(), [&closing]);
    }
}

#[test]
fn a_client_that_says_nothing_loses_its_place() {
    let mut rig = Rig::alive();
    rig.put(EndpointIn::Attached {
        session: ROOSTD,
        roles: [ClientRole::Controller].into(),
    });
    assert!(!turned_away(&rig.wait(4_999), ROOSTD));
    assert!(turned_away(&rig.wait(1), ROOSTD));
}

#[test]
fn only_one_controller_is_served() {
    let mut rig = Rig::running();
    let intruder = SessionId(9);
    assert!(turned_away(
        &rig.attach(intruder, ClientRole::Controller),
        intruder
    ));
    assert_eq!(replies(&rig.command(VmmCommand::Pause)), [Ok(Ack::Done)]);
    rig.put(EndpointIn::Detached(ROOSTD));
    let out = rig.attach(SessionId(10), ClientRole::Controller);
    assert_eq!(observed(&out), Some(RunClass::Paused));
}

#[test]
fn guarded_pause_requires_the_same_vm_run() {
    let mut rig = Rig::running();
    let old = Incarnation::new(UnixMillis(0), [0; 10]);
    let incarnation = common::runtime().incarnation;
    let pause = |incarnation, paused| VmmCommand::SetPaused {
        incarnation,
        paused,
    };
    assert!(refused(&rig.command(pause(old, true))));
    assert_eq!(
        replies(&rig.command(pause(incarnation, true))),
        [Ok(Ack::Done)]
    );
    assert!(refused(&rig.command(pause(old, false))));
    assert_eq!(
        replies(&rig.command(pause(incarnation, false))),
        [Ok(Ack::Done)]
    );
}

#[test]
fn the_latest_disk_failure_must_still_be_out_of_space() {
    let mut rig = Rig::running();
    let disk = "disk-root".parse::<roost_types::DeviceSlot>().unwrap();
    let retry = || VmmCommand::RetryDisk {
        incarnation: common::runtime().incarnation,
        disk: disk.clone(),
    };
    assert!(refused(&rig.command(retry())));
    for no_space in [true, false] {
        rig.put(EndpointIn::Hint(Hint::BlockIoError {
            slot: disk.clone(),
            no_space,
        }));
        assert_eq!(refused(&rig.command(retry())), !no_space);
    }
}

#[test]
fn vmctl_may_stop_but_not_pause() {
    let mut rig = Rig::running();
    rig.attach(VMCTL, ClientRole::Vmctl);
    assert!(refused(&rig.command_as(VMCTL, 1, VmmCommand::Pause)));
    let policy = ToBackend::GuestPolicy(policy());
    let acpi = VmmCommand::Stop(StopMode::Acpi);
    let pressed = rig.command_as(VMCTL, 2, acpi);
    assert_eq!(replies(&pressed), [Ok(Ack::Done)]);
    assert!(turned_away(
        &rig.put(EndpointIn::Frame(VMCTL, &policy)),
        VMCTL
    ));
}

#[test]
fn commands_for_another_vm_are_refused() {
    let mut rig = Rig::running();
    let message = ToBackend::Cmd {
        id: CmdId(5),
        vm: VmId::new(UnixMillis(9), [9; 10]),
        timeout: None,
        cmd: VmmCommand::Stop(StopMode::Quit),
    };
    assert!(refused(&rig.put(EndpointIn::Frame(ROOSTD, &message))));
}

#[test]
fn a_repeated_command_runs_once() {
    let mut rig = Rig::running();
    let pause = || VmmCommand::Pause;
    assert_eq!(
        replies(&rig.command_as(ROOSTD, 50, pause())),
        [Ok(Ack::Done)]
    );
    rig.command(VmmCommand::Resume);

    rig.put(EndpointIn::Detached(ROOSTD));
    rig.attach(ROOSTD, ClientRole::Controller);
    let again = rig.command_as(ROOSTD, 50, pause());
    assert_eq!(replies(&again), [Ok(Ack::Done)]);
    assert_eq!(events(&again), []);
    assert!(refused(&rig.command_as(ROOSTD, 50, VmmCommand::Reset)));

    // Another client counts for itself.
    rig.attach(VMCTL, ClientRole::Vmctl);
    let theirs = rig.command_as(VMCTL, 50, VmmCommand::Probe);
    assert_eq!(replies(&theirs), [Ok(Ack::Done)]);
}

#[test]
fn commands_wait_for_the_first_observation_until_their_time_is_up() {
    let mut rig = Rig::mute();
    let hello = rig.attach(ROOSTD, ClientRole::Controller);
    assert_eq!(observed(&hello), None);
    let incarnation = common::runtime().incarnation;
    for command in [
        VmmCommand::SetPaused {
            incarnation,
            paused: true,
        },
        VmmCommand::SetPaused {
            incarnation,
            paused: false,
        },
        VmmCommand::RetryDisk {
            incarnation,
            disk: "disk-root".parse().unwrap(),
        },
    ] {
        assert_eq!(failure(&rig.command(command)).kind, ErrorKind::ControlLost);
    }
    assert_eq!(replies(&rig.command(VmmCommand::Bringup)), []);
    assert_eq!(replies(&rig.wait(999)), []);
    let error = failure(&rig.wait(1));
    // It never reached the VMM, so it can simply be sent again.
    assert_eq!(
        (error.kind, error.retry),
        (ErrorKind::ControlLost, Retry::Safe)
    );
}

#[test]
fn too_many_waiting_commands_are_refused() {
    let mut rig = Rig::mute();
    rig.attach(ROOSTD, ClientRole::Controller);
    for _ in 0..MAX_PENDING {
        assert_eq!(replies(&rig.command(VmmCommand::Probe)), []);
    }
    let error = failure(&rig.command(VmmCommand::Probe));
    assert!(matches!(error.kind, ErrorKind::ResourceExhausted(_)));
}

#[test]
fn quitting_works_while_another_command_hangs() {
    let mut rig = Rig::running();
    let Machine::Alive(machine) = &mut rig.machine else {
        unreachable!()
    };
    machine.vmm().freeze();
    assert_eq!(replies(&rig.command(VmmCommand::Pause)), []);
    let busy = failure(&rig.command(VmmCommand::Reset));
    assert!(matches!(busy.kind, ErrorKind::Busy { .. }));
    let late = failure(&rig.wait(1_000));
    assert_eq!(late.kind, ErrorKind::Timeout(Phase::Command));
    // Nobody waits for the first command any more, but it may still happen.
    let busy = failure(&rig.command(VmmCommand::Reset));
    assert!(matches!(busy.kind, ErrorKind::Busy { .. }));
    let quit = rig.command(VmmCommand::Stop(StopMode::Quit));
    assert_eq!(replies(&quit), []);
    assert_eq!(events(&quit), [host_stop(StopMode::Quit)]);
}

fn host_stop(mode: StopMode) -> VmmEvent {
    VmmEvent::Hint(Hint::HostStop { mode })
}

/// The guest shuts down in the same way as when it does that by itself.
#[test]
fn roostd_hears_that_the_host_asks_the_guest_to_shut_down() {
    let agent = |command| VmmCommand::Agent(command);
    let acpi = Some(StopMode::Acpi);
    for (command, asks) in [
        (agent(AgentCommand::Shutdown { reboot: false }), acpi),
        (VmmCommand::Stop(StopMode::Acpi), acpi),
        (VmmCommand::Stop(StopMode::Quit), Some(StopMode::Quit)),
        // Only roostd does that, and it knows.
        (agent(AgentCommand::ShutdownIfUnused), None),
        (agent(AgentCommand::Shutdown { reboot: true }), None),
    ] {
        let told: Vec<_> = asks.map(host_stop).into_iter().collect();
        let of_host = |out: &[Output]| {
            let mut events = events(out);
            events.retain(|event| matches!(event, VmmEvent::Hint(Hint::HostStop { .. })));
            events
        };
        let mut rig = Rig::running();
        rig.attach(VMCTL, ClientRole::Vmctl);
        let out = rig.command(command);
        let recorded = out.iter().filter_map(|output| match output {
            EndpointOut::RecordHint(hint @ Hint::HostStop { .. }) => {
                Some(VmmEvent::Hint(hint.clone()))
            }
            _ => None,
        });
        assert_eq!(recorded.collect::<Vec<_>>(), told);
        assert_eq!(of_host(&out), [&told[..], &told].concat());

        // It may have been away, also when the VMM ended.
        for _ in 0..2 {
            rig.put(EndpointIn::Detached(ROOSTD));
            assert_eq!(of_host(&rig.attach(ROOSTD, ClientRole::Controller)), told);
            rig.put(EndpointIn::Exited(ExitInfo::default()));
        }
    }
}

#[test]
fn a_vmm_that_never_answers_is_lost() {
    let mut rig = Rig::running();
    let Machine::Alive(machine) = &mut rig.machine else {
        unreachable!()
    };
    machine.vmm().freeze();
    rig.command(VmmCommand::Probe);
    let out = rig.wait(10_000);
    let lost = |event: &VmmEvent| matches!(event, VmmEvent::ControlLost { .. });
    assert!(events(&out).iter().any(lost));
}

#[test]
fn streams_are_handed_out_once_and_closed_with_their_owner() {
    let mut rig = Rig::running();
    let out = rig.command(serial(1));
    assert!(matches!(
        out[..],
        [EndpointOut::Dial {
            stream: StreamId(1),
            ..
        }]
    ));
    let out = rig.put(EndpointIn::Opened(StreamId(1), Ok(FdToken(7))));
    let ack = Ok(Ack::Stream(StreamId(1)));
    assert_eq!(replies(&out), [ack]);
    assert!(matches!(&out[..], [EndpointOut::Frame { fds, .. }] if fds[..] == [FdToken(7)]));

    // It can be fetched only once, so the reply cannot be repeated.
    let id = rig.ids;
    assert!(refused(&rig.command_as(ROOSTD, id, serial(1))));
    assert!(refused(&rig.command(serial(1))));

    let lost = EndpointIn::ConsoleLost {
        stream: StreamId(1),
        bytes: 12,
    };
    rig.put(lost);
    let probe = rig.command(VmmCommand::Probe);
    let Some(VmmEvent::Observed(seen)) = events(&probe).first().cloned() else {
        panic!("no observation");
    };
    assert_eq!(seen.console_lost_bytes, [(StreamId(1), 12)].into());

    let out = rig.put(EndpointIn::Detached(ROOSTD));
    assert_eq!(out, [EndpointOut::CloseStream(StreamId(1))]);
}

#[test]
fn a_stream_that_opens_too_late_is_dropped() {
    let mut rig = Rig::running();
    let connect = VmmCommand::OpenStream {
        stream: StreamId(1),
        kind: StreamKind::Connect { port: 22 },
    };
    let out = rig.command(connect);
    assert!(matches!(out[..], [EndpointOut::AgentStream { .. }]));
    let out = rig.wait(1_000);
    assert_eq!(failure(&out).kind, ErrorKind::Timeout(Phase::Stream));
    assert!(out.contains(&EndpointOut::CloseStream(StreamId(1))));
    let out = rig.put(EndpointIn::Opened(StreamId(1), Ok(FdToken(3))));
    assert_eq!(out, [EndpointOut::DropFd(FdToken(3))]);

    rig.command(serial(2));
    let error = BackendError::guest_unresponsive("no console");
    let out = rig.put(EndpointIn::Opened(StreamId(2), Err(error.clone())));
    assert_eq!(failure(&out), error);
}

#[test]
fn a_stream_that_ends_is_reported_once() {
    let mut rig = Rig::running();
    rig.command(serial(1));
    rig.put(EndpointIn::Opened(StreamId(1), Ok(FdToken(1))));
    let end = || EndpointIn::StreamClosed(StreamId(1), CloseReason::TooSlow);
    let event = VmmEvent::StreamClosed {
        stream: StreamId(1),
        reason: CloseReason::TooSlow,
    };
    assert_eq!(events(&rig.put(end())), [event]);
    assert_eq!(rig.put(end()), []);
    let close = VmmCommand::CloseStream {
        stream: StreamId(1),
    };
    assert_eq!(replies(&rig.command(close)), [Ok(Ack::NoChange)]);
}

fn agent_report() -> GuestReport {
    let hello = json!({ "proto": 1, "version": "0.1.0", "boot_id": "boot" });
    let report = json!({
        "agent": hello, "arch": "x86_64", "kernel": "", "hostname": "web", "machine_id": "",
        "uptime_ms": 1, "cpus": 1, "memory": 512, "nics": [], "disk_serials": [],
        "smbios_uuid": null,
    });
    serde_json::from_value(report).unwrap()
}

#[test]
fn the_agent_answers_through_the_shell() {
    let mut rig = Rig::running();
    let shutdown = AgentCommand::Shutdown { reboot: false };
    let out = rig.command(VmmCommand::Agent(shutdown.clone()));
    let [.., EndpointOut::AgentCommand(call, command)] = &out[..] else {
        panic!("{out:?}");
    };
    assert_eq!(*command, shutdown);
    let out = rig.put(EndpointIn::AgentReply(*call, Ok(Ack::Done)));
    assert_eq!(replies(&out), [Ok(Ack::Done)]);

    let ready = AgentEvent::ready("0.1.0", "boot");
    rig.put(EndpointIn::Agent(ready.clone()));
    let late = rig.attach(VMCTL, ClientRole::Vmctl);
    assert_eq!(events(&late).last(), Some(&VmmEvent::Agent(ready.clone())));

    // Roostd would wait for the next report otherwise, and the guest gives one only now and then.
    let mut hears = |agent: AgentEvent| {
        rig.put(EndpointIn::Agent(agent));
        rig.put(EndpointIn::Detached(VMCTL));
        let mut events = events(&rig.attach(VMCTL, ClientRole::Vmctl));
        events.retain(|event| matches!(event, VmmEvent::Agent(_)));
        events
    };
    let report = AgentEvent::report(agent_report());
    let both = [ready, report.clone()].map(VmmEvent::Agent);
    for _ in 0..2 {
        assert_eq!(hears(report.clone()), both);
    }
    let lost = AgentEvent::lost("it hung up");
    assert_eq!(hears(lost.clone()), [VmmEvent::Agent(lost)]);
}

/// shows net.forward-use on any
#[test]
fn a_client_hears_whether_somebody_would_see_the_use_of_a_port() {
    let mut rig = Rig::running();
    let ports = |out: &[Output]| {
        let mut events = events(out);
        events.retain(|event| matches!(event, VmmEvent::Ports(_)));
        events
    };
    let events = [PortEvent::Watched, PortEvent::Used, PortEvent::UsedBefore];
    let [watched, used, used_before] = events.map(VmmEvent::Ports);
    // Nobody has said so yet.
    assert_eq!(ports(&rig.attach(VMCTL, ClientRole::Vmctl)), []);
    let both = [watched.clone(), watched.clone()];
    assert_eq!(ports(&rig.put(EndpointIn::Ports(PortEvent::Watched))), both);
    rig.put(EndpointIn::Detached(VMCTL));
    let nothing_else = [watched.clone()];
    assert_eq!(ports(&rig.attach(VMCTL, ClientRole::Vmctl)), nothing_else);
    let both = [used.clone(), used];
    assert_eq!(ports(&rig.put(EndpointIn::Ports(PortEvent::Used))), both);

    // It was not there then, and cannot take it for something that happens now.
    rig.put(EndpointIn::Detached(VMCTL));
    let both = [watched, used_before];
    assert_eq!(ports(&rig.attach(VMCTL, ClientRole::Vmctl)), both);
    rig.put(EndpointIn::Exited(ExitInfo::default()));
    assert_eq!(ports(&rig.put(EndpointIn::Ports(PortEvent::Used))), []);
    rig.put(EndpointIn::Detached(VMCTL));
    assert_eq!(ports(&rig.attach(VMCTL, ClientRole::Vmctl)), []);
}

#[test]
fn guests_are_served_only_under_the_policy_of_this_incarnation() {
    let mut rig = Rig::running();
    let guest = |rig: &mut Rig| {
        let out = rig.put(EndpointIn::GuestConnection(FdToken(5)));
        let forwarded = frames(&out).any(|f| matches!(f, FromBackend::GuestRequest { .. }));
        assert_ne!(forwarded, out == [EndpointOut::DropFd(FdToken(5))]);
        forwarded
    };
    assert!(!guest(&mut rig));
    let stale = GuestPolicy {
        incarnation: Incarnation::new(UnixMillis(0), [0; 10]),
        ..policy()
    };
    assert_eq!(
        rig.put(EndpointIn::Frame(ROOSTD, &ToBackend::GuestPolicy(stale))),
        []
    );
    assert!(!guest(&mut rig));
    let current = ToBackend::GuestPolicy(policy());
    let out = rig.put(EndpointIn::Frame(ROOSTD, &current));
    assert_eq!(out, [EndpointOut::GuestPolicy(Some(policy()))]);
    assert!(guest(&mut rig));
    let out = rig.put(EndpointIn::Detached(ROOSTD));
    assert_eq!(out, [EndpointOut::GuestPolicy(None)]);
    assert!(!guest(&mut rig));
}

#[test]
fn refused_requests_are_counted_and_reported_once_a_second() {
    let mut rig = Rig::running();
    let refuse = |rig: &mut Rig, reason| {
        let refused = GuestRefused::new(reason, "GET", "/v1/vms", 1);
        rig.put(EndpointIn::GuestRefused(refused))
    };
    let counts = |out: &[Output]| -> Vec<_> {
        let refused = frames(out).filter_map(|frame| match frame {
            FromBackend::GuestRefused(refused) => Some((refused.reason, refused.count)),
            _ => None,
        });
        refused.collect()
    };
    let budget = GuestRefusal::OverBudget;
    assert_eq!(counts(&refuse(&mut rig, budget)), [(budget, 1)]);
    for _ in 0..100 {
        assert_eq!(counts(&refuse(&mut rig, budget)), []);
    }
    let header = GuestRefusal::RefusedHeader;
    assert_eq!(counts(&refuse(&mut rig, header)), [(header, 1)]);
    assert_eq!(counts(&rig.wait(1_000)), [(budget, 100)]);
    assert_eq!(counts(&rig.wait(60_000)), []);
}

#[test]
fn an_exit_is_reported_once_and_remembered() {
    let mut rig = Rig::running();
    rig.attach(VMCTL, ClientRole::Vmctl);
    let killed = ExitInfo {
        signal: Some(9),
        ..ExitInfo::default()
    };
    let out = rig.put(EndpointIn::Exited(killed));
    let exited = VmmEvent::Exited {
        cause: StopCause::Killed { signal: 9 },
    };
    assert_eq!(events(&out), [exited.clone(), exited]);
    assert_eq!(rig.put(EndpointIn::Exited(killed)), []);

    let quit = rig.command(VmmCommand::Stop(StopMode::Quit));
    assert_eq!(replies(&quit), [Ok(Ack::NoChange)]);
    let error = failure(&rig.command(VmmCommand::Bringup));
    assert!(matches!(
        error.kind,
        ErrorKind::Conflict {
            state: RunClass::Exited,
            ..
        }
    ));
    let probe = rig.command(VmmCommand::Probe);
    assert_eq!(observed(&probe), Some(RunClass::Exited));

    rig.put(EndpointIn::Detached(ROOSTD));
    let out = rig.attach(ROOSTD, ClientRole::Controller);
    assert_eq!(observed(&out), Some(RunClass::Exited));
}

#[test]
fn hints_of_an_earlier_endpoint_explain_the_exit() {
    let plan = common::plan(Mood::Nominal);
    let info = roost_translate::EndpointInfo {
        name: "test".into(),
        hosting: roost_vmm_proto::Hosting::InProcess,
    };
    let panicked = Hint::GuestPanicked { info: None };
    let endpoint = FakeEndpoint::new(&plan, &common::runtime(), info, [panicked]);
    let mut rig = Rig::new(Machine::Mute(Box::new(endpoint)));
    let ended = ExitInfo {
        code: Some(0),
        ..ExitInfo::default()
    };
    rig.put(EndpointIn::Exited(ended));
    let out = rig.attach(ROOSTD, ClientRole::Controller);
    let Some(VmmEvent::Observed(seen)) = events(&out).first().cloned() else {
        panic!("no observation");
    };
    let roost_vmm_proto::RunState::Exited { cause } = seen.run else {
        panic!("not exited");
    };
    assert_eq!(cause.kind(), StopCauseKind::GuestPanic);
}
