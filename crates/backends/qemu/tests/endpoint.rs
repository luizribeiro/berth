#![allow(clippy::unwrap_used)]

//! The endpoint against what a real QEMU said, and against what no QEMU would say.

mod common;

use std::collections::VecDeque;

use common::{QCOW2, bare, facts, lower, with_disk};
use proptest::{collection::vec, prelude::*, sample::select};
use roost_backend_qemu::{
    QemuEndpoint, QemuLower, QemuRpc, QemuTranslate, QmpCodec, QmpIn, QmpOut,
};
use roost_lower::{Lower, RuntimeView};
use roost_translate::{
    ChannelId, Codec, CodecError, Completion, EndpointInfo, FdToken, Happening, InProcess, Rpc,
    StreamRecipe, Vmm,
    campaign::{Act, Campaign, Simulation},
    transcript::Replay,
};
use roost_types::{Epoch, Generation, GiB, Incarnation, Millis, UnixMillis, VmId};
use roost_vmm_proto::{
    Ack, BackendError, CloseReason, ErrorKind, ExitInfo, Hosting, StopMode, VmmCommand,
    model::{FaultClass, GuestAction},
};
use serde_json::{Map, Value, json};

fn runtime() -> RuntimeView {
    RuntimeView {
        vm: VmId::new(UnixMillis(1), [1; 10]),
        generation: Generation(1),
        incarnation: Incarnation::new(UnixMillis(1), [2; 10]),
        epoch: Epoch(1),
    }
}

fn campaign<V: Simulation<QemuTranslate>>(vmm: V) -> Campaign<QemuTranslate, V> {
    // The transcripts are about a VM with this disk.
    let plan = lower(&with_disk(bare(), "d0", QCOW2));
    let info = EndpointInfo {
        name: "test".into(),
        hosting: Hosting::InProcess,
    };
    let endpoint = QemuEndpoint::new(&plan.native, &runtime(), info, []);
    let machine = InProcess::new(Millis(0), endpoint, vmm);
    Campaign::new(machine, &QemuLower::declared(&facts()))
}

type Recorded = Campaign<QemuTranslate, Replay<QemuTranslate>>;

/// Plays a transcript that `roost-conformance --record` wrote.
fn recorded(transcript: &str) -> Recorded {
    campaign(Replay::parse(transcript).unwrap())
}

/// Returns every event.
fn replay(mut campaign: Recorded, acts: &[Act]) -> String {
    let mut play = || {
        campaign.act(&Act::Reconnect)?;
        for act in acts {
            match act {
                Act::Command(command) => {
                    let reply = campaign.request(command.clone())?;
                    reply.map(|_| ()).map_err(|error| error.to_string())?;
                }
                act => campaign.act(act)?,
            }
        }
        campaign.until("the end of the transcript", Millis(60_000), |campaign| {
            campaign.vmm_ref().is_over()
        })?;
        campaign.settle(Millis(60_000))
    };
    let result: Result<(), String> = play();
    result.unwrap_or_else(|problem| panic!("{problem}\n{}", campaign.story()));
    let events = campaign.log().iter();
    events
        .map(|(_, _, event)| format!("{}\n", serde_json::to_string(event).unwrap()))
        .collect()
}

macro_rules! transcripts {
    ($($name:ident: $acts:expr;)+) => {$(
        #[test]
        fn $name() {
            let transcript = include_str!(concat!("transcripts/", stringify!($name), ".jsonl"));
            insta::assert_snapshot!(replay(recorded(transcript), &$acts));
        }
    )+};
}

const fn command(command: VmmCommand) -> Act {
    Act::Command(command)
}
const START: Act = command(VmmCommand::Bringup);

transcripts! {
    pause_stops_the_guest:
        [START, command(VmmCommand::Pause), command(VmmCommand::Resume)];
    reset_wakes_a_paused_vm:
        [START, command(VmmCommand::Pause), command(VmmCommand::Reset)];
    guest_reset_keeps_the_vmm:
        [START, Act::Guest(GuestAction::Reboot)];
    power_button_reaches_the_guest:
        [START, command(VmmCommand::Stop(StopMode::Acpi))];
    hung_guest_ignores_the_power_button:
        [
            START,
            Act::Guest(GuestAction::Hang),
            command(VmmCommand::Stop(StopMode::Acpi)),
            command(VmmCommand::Stop(StopMode::Quit)),
        ];
    guest_poweroff_is_reported:
        [START, Act::Guest(GuestAction::Poweroff)];
    guest_crash_is_reported:
        [START, Act::Guest(GuestAction::Panic)];
    killed_vmm_is_reported:
        [START, Act::Fault(FaultClass::KillVmm)];
    vm_survives_garbage_on_the_control_channel:
        [START, command(VmmCommand::Probe)];
    statistics:
        [START, command(VmmCommand::QueryStats)];
}

#[test]
fn full_pool_pauses_the_guest() {
    let transcript = include_str!("transcripts/full_pool_pauses_the_guest.jsonl");
    let acts = [
        START,
        Act::Wait(Millis(1000)),
        command(VmmCommand::Resume),
        command(VmmCommand::Probe),
    ];
    insta::assert_snapshot!(replay(recorded(transcript).without_model(), &acts));
}

#[test]
fn whoever_connects_later_learns_why_the_guest_is_paused() {
    let transcript = include_str!("transcripts/full_pool_pauses_the_guest.jsonl");
    let acts = [
        START,
        Act::Wait(Millis(1000)),
        Act::Reconnect,
        command(VmmCommand::RetryDisk {
            incarnation: runtime().incarnation,
            disk: "disk-d0".parse().unwrap(),
        }),
        command(VmmCommand::Probe),
    ];
    let story = replay(recorded(transcript).without_model(), &acts);
    let times = story.matches(r#""no_space":true"#).count();
    assert_eq!(times, 2, "{story}");
    assert!(story.contains(r#""run":{"t":"running"}"#), "{story}");
}

/// Statistics may be asked for at any time, also before QEMU has answered `system_reset`.
#[test]
fn a_question_during_a_reset_does_not_leave_the_guest_paused() {
    let mut rpc = QemuRpc::attach(&lower(&bare()).native, &runtime());
    let done = |value| QmpIn::Return { id: None, value };
    rpc.command(&VmmCommand::Reset).unwrap();
    rpc.command(&VmmCommand::QueryStats).unwrap();
    let Completion::Then(next) = rpc
        .complete(&VmmCommand::Reset, &[done(json!({}))])
        .unwrap()
    else {
        panic!("nobody wakes the guest");
    };
    assert_eq!(next[0].execute, "cont");
    let stats = rpc.complete(&VmmCommand::QueryStats, &[done(json!([]))]);
    assert!(matches!(stats, Ok(Completion::Done(Ack::Stats(_)))));
    let reset = rpc.complete(&VmmCommand::Reset, &[done(json!({}))]);
    assert!(matches!(reset, Ok(Completion::Done(Ack::Done))));
}

/// QEMU cuts off a disk that it is told a smaller size for.
#[test]
fn a_disk_is_measured_before_it_gets_another_size() {
    let plan = lower(&with_disk(bare(), "d0", QCOW2));
    let mut rpc = QemuRpc::attach(&plan.native, &runtime());
    let grow = |disk: &str| VmmCommand::GrowDisk {
        disk: disk.parse().unwrap(),
        size: GiB(20),
    };
    let done = |value| QmpIn::Return { id: None, value };
    let blocks = |size: Value| {
        let disk = json!({ "node-name": "disk-0", "image": { "virtual-size": size } });
        done(json!([{ "inserted": { "node-name": "base-0" } }, { "inserted": disk }]))
    };
    let mut told = |size: Value| {
        let asked = rpc.command(&grow("disk-d0")).unwrap();
        assert_eq!(asked[0].execute, "query-block");
        rpc.complete(&grow("disk-d0"), &[blocks(size)])
    };
    for size in [20u64 << 30, 21 << 30, u64::MAX] {
        let same = told(json!(size));
        assert!(matches!(same, Ok(Completion::Done(Ack::NoChange))));
    }
    for nonsense in [json!(-1), json!("large"), json!(null)] {
        let kind = told(nonsense).map(|_| ()).unwrap_err().kind;
        assert_eq!(kind, ErrorKind::Protocol);
    }
    let Ok(Completion::Then(next)) = told(json!((20u64 << 30) - 1)) else {
        panic!("the disk stays as it is");
    };
    let sized = json!({ "node-name": "disk-0", "size": 20u64 << 30 });
    assert_eq!(
        (&*next[0].execute, &next[0].arguments),
        ("block_resize", &sized)
    );
    let resized = rpc.complete(&grow("disk-d0"), &[done(json!({}))]);
    assert!(matches!(resized, Ok(Completion::Done(Ack::Done))));
    let missing = rpc.command(&grow("disk-d1")).unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Refused);
}

/// Answers every request with the next thing that came to its mind.
struct Hostile {
    thoughts: VecDeque<Thought>,
    coming: VecDeque<Happening<QmpIn>>,
}

#[derive(Clone, Debug)]
enum Thought {
    Return(Value),
    /// With an id that nobody sent.
    Stray(Value),
    Error(String),
    Event(String, Value),
    HangUp(ChannelId),
    Exit(Option<i32>),
    Silence,
}

impl Vmm<QemuTranslate> for Hostile {
    fn dial(&mut self, _now: Millis, channel: ChannelId) {
        let version = json!({ "qemu": { "major": -1 } });
        self.coming.extend([
            Happening::Connected(channel),
            Happening::Message(channel, QmpIn::Greeting { version }),
        ]);
    }

    fn receive(&mut self, _now: Millis, channel: ChannelId, msg: QmpOut) {
        let id = Some(msg.id);
        let said = match self.thoughts.pop_front() {
            None => QmpIn::Return {
                id,
                value: json!({}),
            },
            Some(Thought::Return(value)) => QmpIn::Return { id, value },
            Some(Thought::Stray(value)) => QmpIn::Return {
                id: Some(msg.id.wrapping_add(7)),
                value,
            },
            Some(Thought::Error(class)) => QmpIn::Error {
                id,
                description: class.clone(),
                class,
            },
            Some(Thought::Event(name, data)) => QmpIn::Event { name, data },
            Some(Thought::HangUp(channel)) => {
                let closed = Happening::Closed(channel, CloseReason::PeerClosed);
                return self.coming.push_back(closed);
            }
            Some(Thought::Exit(code)) => {
                let exit = ExitInfo {
                    code,
                    ..ExitInfo::default()
                };
                return self.coming.push_back(Happening::Exited(exit));
            }
            Some(Thought::Silence) => return,
        };
        self.coming.push_back(Happening::Message(channel, said));
    }

    fn poll_timeout(&self) -> Option<Millis> {
        None
    }

    fn next(&mut self, _now: Millis) -> Option<Happening<QmpIn>> {
        self.coming.pop_front()
    }
}

impl Simulation<QemuTranslate> for Hostile {
    fn guest(&mut self, _now: Millis, _action: GuestAction) {}
    fn fault(&mut self, _now: Millis, _fault: FaultClass) {}
    fn open(&mut self, _fd: FdToken, _recipe: &StreamRecipe) -> Result<(), BackendError> {
        Err(BackendError::protocol("no"))
    }
}

/// JSON that has the names a real reply has, in places where they make no sense.
fn values() -> impl Strategy<Value = Value> {
    let names = select(vec![
        "status",
        "qemu",
        "major",
        "minor",
        "micro",
        "name",
        "inserted",
        "node-name",
        "io-status",
        "stats",
        "rd_bytes",
        "wr_bytes",
        "qdev",
        "image",
        "virtual-size",
        "guest",
        "reason",
        "action",
        "nospace",
        "info",
    ]);
    let texts = select(vec![
        "",
        "ok",
        "failed",
        "running",
        "paused",
        "prelaunch",
        "io-error",
        "internal-error",
        "stop",
        "guest-panic",
        "pc-q35-11.1-machine",
        "-machine",
        "disk-",
        "disk-d0",
        "/machine/peripheral",
        "\u{0}\u{1b}[2J",
    ]);
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        texts.prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 40, 6, move |inner| {
        prop_oneof![
            vec(inner.clone(), 0..6).prop_map(Value::from),
            vec((names.clone(), inner), 0..6).prop_map(|fields| {
                let fields = fields
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value));
                Value::Object(fields.collect::<Map<_, _>>())
            }),
        ]
    })
}

fn thoughts() -> impl Strategy<Value = Thought> {
    let events = select(vec![
        "STOP",
        "RESUME",
        "SHUTDOWN",
        "RESET",
        "GUEST_PANICKED",
        "WATCHDOG",
        "BLOCK_IO_ERROR",
        "NO_SUCH_EVENT",
    ]);
    let channel = select(vec![ChannelId::Control, ChannelId::Events]);
    // What a real QEMU answers to the five questions of an observation, or something close.
    let plausible = select(vec![
        json!({}),
        json!([]),
        json!({ "status": "prelaunch" }),
        json!({ "status": "running" }),
        json!({ "status": "io-error" }),
        json!({ "qemu": { "major": 11, "minor": 1, "micro": u64::MAX } }),
        json!("pc-q35-11.1-machine"),
        json!([{ "name": "disk-d0" }, { "name": "disk-" }, { "name": 5 }]),
        json!([{ "inserted": { "node-name": "disk-0", "image": { "virtual-size": 1 } } }]),
    ]);
    prop_oneof![
        8 => plausible.prop_map(Thought::Return),
        4 => values().prop_map(Thought::Return),
        1 => values().prop_map(Thought::Stray),
        1 => ".{0,40}".prop_map(Thought::Error),
        2 => (events, values()).prop_map(|(name, data)| Thought::Event(name.to_owned(), data)),
        1 => channel.prop_map(Thought::HangUp),
        1 => proptest::option::of(any::<i32>()).prop_map(Thought::Exit),
        1 => Just(Thought::Silence),
    ]
}

fn acts() -> impl Strategy<Value = Act> {
    select(vec![
        START,
        command(VmmCommand::Probe),
        command(VmmCommand::Pause),
        command(VmmCommand::Resume),
        command(VmmCommand::Reset),
        command(VmmCommand::QueryStats),
        command(VmmCommand::GrowDisk {
            disk: "disk-d0".parse().unwrap(),
            size: GiB(20),
        }),
        command(VmmCommand::Stop(StopMode::Acpi)),
        command(VmmCommand::Stop(StopMode::Quit)),
        Act::Reconnect,
        Act::Wait(Millis(500)),
        Act::Wait(Millis(20_000)),
    ])
}

fn decode(chunks: &[&[u8]]) -> Result<Vec<QmpIn>, CodecError> {
    let mut codec = QmpCodec::default();
    let mut messages = Vec::new();
    for chunk in chunks {
        codec.decode(chunk, &mut messages)?;
    }
    Ok(messages)
}

proptest! {
    /// The model may well object, for this VMM breaks every rule. It must not take the proxy down.
    #[test]
    fn a_hostile_vmm_is_survived(
        thoughts in vec(thoughts(), 0..60),
        acts in vec(acts(), 0..12),
    ) {
        let vmm = Hostile { thoughts: thoughts.into(), coming: VecDeque::new() };
        let _ = campaign(vmm).run(&acts);
    }

    #[test]
    fn any_bytes_are_survived(chunks in vec(vec(any::<u8>(), 0..200), 0..20)) {
        let chunks: Vec<_> = chunks.iter().map(Vec::as_slice).collect();
        let _ = decode(&chunks);
    }

    #[test]
    fn any_json_is_survived(value in values(), key in select(vec!["QMP", "return", "error", "event", "id"])) {
        let line = format!("{}\n", json!({ key: value }));
        let _ = decode(&[line.as_bytes()]);
        let line = format!("{value}\n");
        let _ = decode(&[line.as_bytes()]);
    }

    #[test]
    fn it_does_not_matter_how_the_bytes_arrive(
        values in vec(values(), 1..6),
        size in 1usize..40,
    ) {
        let lines = values.iter().zip(0..).map(|(value, id)| {
            format!("{}\r\n", json!({ "return": value, "id": id }))
        });
        let bytes = lines.collect::<String>().into_bytes();
        let chunks: Vec<_> = bytes.chunks(size).collect();
        let expected = values.into_iter().zip(0..).map(|(value, id)| QmpIn::Return {
            id: Some(id),
            value,
        });
        prop_assert_eq!(decode(&chunks).unwrap(), expected.collect::<Vec<_>>());
    }
}

#[test]
fn an_endless_line_is_cut_off() {
    let chunk: &[u8] = &[b' '; 1 << 16];
    assert!(decode(&[chunk; 16]).is_ok());
    assert_eq!(decode(&[chunk; 17]).unwrap_err(), CodecError::TooLarge);
}

#[test]
fn deep_nesting_is_an_error() {
    let line = format!("{{\"return\":{}\n", "[".repeat(100_000));
    assert!(decode(&[line.as_bytes()]).is_err());
}

#[test]
fn messages_of_nobody_are_errors() {
    for line in [
        "{}",
        "[]",
        "null",
        "{\"return\":{},\"id\":\"1\"}",
        "{\"error\":{}}",
        "{\"event\":1}",
        "\u{0}",
    ] {
        let result = decode(&[line.as_bytes(), b"\n"]);
        assert!(result.is_err(), "{line} became {result:?}");
    }
}

#[test]
fn a_refusal_keeps_the_words_of_qemu() {
    let line = br#"{"id":3,"error":{"class":"GenericError","desc":"Resetting the Virtual Machine is required"}}"#;
    let expected = QmpIn::Error {
        id: Some(3),
        class: "GenericError".into(),
        description: "Resetting the Virtual Machine is required".into(),
    };
    assert_eq!(decode(&[line, b"\n"]).unwrap(), [expected]);
}
