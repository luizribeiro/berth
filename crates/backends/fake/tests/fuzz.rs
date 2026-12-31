#![allow(clippy::unwrap_used)]

//! Hostile clients, a hostile VMM and a confused shell, all at once.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use proptest::{collection::vec, prelude::*, sample::select};
use roost_backend_fake::{FakeEvent, FakeIn, FakeReply, FakeRun, Mood};
use roost_translate::{ChannelId, EndpointIn, EndpointOut, FdToken, NativeIn, SessionId};
use roost_types::{Millis, SemVer, UnixMillis, VmId};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, BackendError, ClientRole, CloseReason, CmdId, ExitInfo,
    FromBackend, GuestBudget, GuestPolicy, GuestRefusal, GuestRefused, Hint, PROTO, PortEvent,
    StopMode, StreamId, StreamKind, ToBackend, VmmCommand, VmmEvent, encode,
};

#[derive(Clone, Debug)]
enum Input {
    Attach(u64, BTreeSet<ClientRole>),
    Detach(u64),
    Frame(u64, ToBackend),
    Connected(ChannelId),
    Message(ChannelId, FakeIn),
    /// The next reply that a well-behaved VMM would give.
    Answer(FakeReply),
    Closed(ChannelId),
    Opened(u32, bool),
    StreamClosed(u32),
    AgentReply,
    Guest,
    Refused,
    Hint,
    Agent,
    Ports(PortEvent),
    Exited,
    Wait(u64),
}

fn commands() -> impl Strategy<Value = VmmCommand> {
    let stream = (0u32..4).prop_map(StreamId);
    let kind = select(vec![
        StreamKind::Serial { port: 0, replay: 0 },
        StreamKind::Connect { port: 1 },
        StreamKind::Vsock { port: 1000 },
        StreamKind::Unknown,
    ]);
    prop_oneof![
        select(vec![
            VmmCommand::Bringup,
            VmmCommand::Probe,
            VmmCommand::Pause,
            VmmCommand::Resume,
            VmmCommand::Reset,
            VmmCommand::Stop(StopMode::Acpi),
            VmmCommand::Stop(StopMode::Quit),
            VmmCommand::Stop(StopMode::Unknown),
            VmmCommand::QueryStats,
            VmmCommand::Agent(AgentCommand::Report),
            VmmCommand::Agent(AgentCommand::Unknown),
            VmmCommand::Unknown,
        ]),
        (stream.clone(), kind).prop_map(|(stream, kind)| VmmCommand::OpenStream { stream, kind }),
        stream.prop_map(|stream| VmmCommand::CloseStream { stream }),
        (0u64..12).prop_map(|cmd| VmmCommand::Cancel { cmd: CmdId(cmd) }),
    ]
}

fn frames() -> impl Strategy<Value = ToBackend> {
    let roles = select(vec![
        ClientRole::Controller,
        ClientRole::Vmctl,
        ClientRole::Unknown,
    ]);
    let timeout = proptest::option::of(any::<u64>().prop_map(Millis));
    prop_oneof![
        3 => roles.prop_map(|client| ToBackend::Hello { proto: PROTO, client }),
        1 => any::<bool>().prop_map(|self_enabled| ToBackend::GuestPolicy(GuestPolicy {
            incarnation: common::runtime().incarnation,
            self_enabled,
            budget: GuestBudget::default(),
        })),
        12 => (0u64..12, commands(), timeout, 0u8..20).prop_map(|(id, cmd, timeout, other)| {
            let stranger = VmId::new(UnixMillis(5), [5; 10]);
            ToBackend::Cmd {
                id: CmdId(id),
                vm: if other == 0 { stranger } else { common::runtime().vm },
                timeout,
                cmd,
            }
        }),
        1 => Just(ToBackend::Unknown),
    ]
}

fn replies() -> impl Strategy<Value = FakeReply> {
    let version = SemVer::new(1, 0, 0);
    select(vec![
        FakeReply::Done,
        FakeReply::Status {
            run: FakeRun::Prelaunch,
            version,
        },
        FakeReply::Status {
            run: FakeRun::Running,
            version,
        },
        FakeReply::Status {
            run: FakeRun::Paused,
            version,
        },
        FakeReply::Stats(Default::default()),
    ])
}

fn inputs() -> impl Strategy<Value = Input> {
    let session = 0u64..5;
    let channel = select(vec![
        ChannelId::Control,
        ChannelId::Control,
        ChannelId::Events,
    ]);
    let message = prop_oneof![
        Just(FakeIn::Greeting),
        (0u64..20, replies()).prop_map(|(serial, reply)| FakeIn::Reply {
            serial,
            result: Ok(reply),
        }),
        (0u64..20).prop_map(|serial| FakeIn::Reply {
            serial,
            result: Err("no".into()),
        }),
        select(vec![
            FakeEvent::StateChanged,
            FakeEvent::Panicked,
            FakeEvent::Shutdown
        ])
        .prop_map(FakeIn::Event),
    ];
    let roles = select(vec![
        [ClientRole::Controller].into(),
        [ClientRole::Vmctl].into(),
        [ClientRole::Controller, ClientRole::Vmctl].into(),
        BTreeSet::new(),
    ]);
    prop_oneof![
        3 => (session.clone(), roles).prop_map(|(session, roles)| Input::Attach(session, roles)),
        1 => session.clone().prop_map(Input::Detach),
        12 => (session, frames()).prop_map(|(session, frame)| Input::Frame(session, frame)),
        3 => channel.clone().prop_map(Input::Connected),
        2 => (channel.clone(), message).prop_map(|(channel, msg)| Input::Message(channel, msg)),
        12 => replies().prop_map(Input::Answer),
        1 => channel.prop_map(Input::Closed),
        3 => (0u32..4, any::<bool>()).prop_map(|(stream, ok)| Input::Opened(stream, ok)),
        1 => (0u32..4).prop_map(Input::StreamClosed),
        2 => Just(Input::AgentReply),
        1 => Just(Input::Guest),
        1 => Just(Input::Refused),
        1 => Just(Input::Hint),
        1 => Just(Input::Agent),
        1 => select(vec![PortEvent::Watched, PortEvent::Used]).prop_map(Input::Ports),
        1 => prop_oneof![9 => Just(Input::Hint), 1 => Just(Input::Exited)],
        3 => (0u64..20_000).prop_map(Input::Wait),
    ]
}

proptest! {
    #[test]
    fn the_endpoint_keeps_its_promises_whatever_comes(inputs in vec(inputs(), 0..120)) {
        let plan = common::plan(Mood::Nominal);
        let mut endpoint = common::endpoint(&plan);
        let mut now = Millis(0);
        let mut serials = Vec::new();
        let mut calls = Vec::new();
        let mut fds = 0;
        let mut held = BTreeSet::new();
        // The last sequence number that every client got. A closed client is not in here.
        let mut clients: BTreeMap<SessionId, u64> = BTreeMap::new();
        let mut numbers = 0;
        let mut names = BTreeMap::new();

        for input in inputs {
            let fd = FdToken(fds);
            let session = |names: &BTreeMap<u64, SessionId>, name: u64| {
                names.get(&name).copied().unwrap_or(SessionId(u64::MAX))
            };
            let message;
            let frame;
            let input = match input {
                Input::Attach(name, roles) => {
                    if clients.contains_key(&session(&names, name)) {
                        continue;
                    }
                    numbers += 1;
                    names.insert(name, SessionId(numbers));
                    clients.insert(SessionId(numbers), 0);
                    EndpointIn::Attached { session: SessionId(numbers), roles }
                }
                Input::Detach(name) => {
                    let session = session(&names, name);
                    clients.remove(&session);
                    EndpointIn::Detached(session)
                }
                Input::Frame(name, sent) => {
                    frame = sent;
                    EndpointIn::Frame(session(&names, name), &frame)
                }
                Input::Connected(channel) => {
                    serials.clear();
                    EndpointIn::Native(channel, NativeIn::Connected)
                }
                Input::Message(channel, sent) => {
                    message = sent;
                    EndpointIn::Native(channel, NativeIn::Msg(&message))
                }
                Input::Answer(reply) => {
                    if serials.is_empty() {
                        continue;
                    }
                    let (channel, serial) = serials.remove(0);
                    message = FakeIn::Reply { serial, result: Ok(reply) };
                    EndpointIn::Native(channel, NativeIn::Msg(&message))
                }
                Input::Closed(channel) => {
                    EndpointIn::Native(channel, NativeIn::Closed(CloseReason::PeerClosed))
                }
                Input::Opened(stream, true) => {
                    fds += 1;
                    held.insert(fd);
                    EndpointIn::Opened(StreamId(stream), Ok(fd))
                }
                Input::Opened(stream, false) => {
                    let error = BackendError::guest_unresponsive("no");
                    EndpointIn::Opened(StreamId(stream), Err(error))
                }
                Input::StreamClosed(stream) => {
                    EndpointIn::StreamClosed(StreamId(stream), CloseReason::PeerClosed)
                }
                Input::AgentReply => match calls.pop() {
                    Some(call) => EndpointIn::AgentReply(call, Ok(Ack::Done)),
                    None => continue,
                },
                Input::Guest => {
                    fds += 1;
                    held.insert(fd);
                    EndpointIn::GuestConnection(fd)
                }
                Input::Refused => {
                    let refused = GuestRefused::new(GuestRefusal::Malformed, "", "", u32::MAX);
                    EndpointIn::GuestRefused(refused)
                }
                Input::Hint => EndpointIn::Hint(Hint::Watchdog),
                Input::Agent => EndpointIn::Agent(AgentEvent::lost("x")),
                Input::Ports(event) => EndpointIn::Ports(event),
                Input::Exited => EndpointIn::Exited(ExitInfo::default()),
                Input::Wait(time) => {
                    now.0 += time;
                    EndpointIn::Tick
                }
            };
            let mut out = Vec::new();
            endpoint.handle(now, input, &mut out);
            for output in out {
                match output {
                    EndpointOut::Frame { session, frame, fds } => {
                        encode(&*frame).unwrap();
                        prop_assert_eq!(usize::from(frame.offer().is_some()), fds.len());
                        for fd in fds {
                            prop_assert!(held.remove(&fd), "{:?} twice", fd);
                        }
                        let last = clients.get_mut(&session);
                        prop_assert!(last.is_some(), "{:?} to a client that is gone", frame);
                        if let (Some(last), FromBackend::Event { seq, event, .. }) = (last, *frame) {
                            *last += 1;
                            prop_assert_eq!(seq, *last);
                            let first = matches!(event, VmmEvent::Observed(_));
                            prop_assert!(seq > 1 || first, "{:?} came first", event);
                        }
                    }
                    EndpointOut::CloseSession(session) => {
                        prop_assert!(clients.remove(&session).is_some());
                    }
                    EndpointOut::DropFd(fd) => prop_assert!(held.remove(&fd), "{:?} twice", fd),
                    EndpointOut::Native { channel, msg } => serials.push((channel, msg.serial)),
                    EndpointOut::AgentCommand(call, _) => calls.push(call),
                    _ => {}
                }
            }
            prop_assert!(held.is_empty(), "the endpoint sits on {:?}", held);
        }
    }
}
