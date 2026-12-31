#![allow(clippy::unwrap_used)]

use proptest::{collection::vec, prelude::*};
use roost_caps::Cap;
use roost_forms::{Sample, again, forms};
use roost_types::{
    AgentHello, Arch, Epoch, ExecRequest, Generation, GiB, GuestActivity, GuestReport, Incarnation,
    Mac, MiB, Millis, NicReport, PtySize, SemVer, UnixMillis, VmId,
};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, AgentRefusal, BackendError, ClientRole, CloseReason, CmdId,
    CmdIds, Decoded, EndpointHello, ErrorKind, Fetch, FrameDecoder, FrameError, FrameKind,
    FromBackend, GuestBudget, GuestPolicy, GuestRefusal, GuestRefused, HEADER_LEN, Hint, Hosting,
    MAX_AGENT_ITEMS, MAX_AGENT_TEXT, MAX_BODY, MAX_ITEMS, MAX_TEXT, Message, NativeError, Observed,
    PROTO, PauseReason, Phase, PortEvent, Retry, RunState, StopCause, StopCauseKind, StopMode,
    StreamId, StreamKind, ToBackend, VmStats, VmmCommand, VmmEvent, encode,
};
use serde_json::{Value, json};

fn vm() -> VmId {
    VmId::new(UnixMillis(1_798_160_400_000), [1; 10])
}

fn incarnation() -> Incarnation {
    Incarnation::new(UnixMillis(1_798_160_400_000), [2; 10])
}

fn decode(bytes: &[u8]) -> Result<Option<Decoded>, FrameError> {
    let mut decoder = FrameDecoder::default();
    decoder.push(bytes);
    decoder.take()
}

/// The bytes of a frame with any header.
fn frame(kind: u8, body: &Value) -> Vec<u8> {
    let body = body.to_string();
    let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
    bytes.extend([0, kind, 0, 0]);
    bytes.extend(body.as_bytes());
    bytes
}

fn command(cmd: VmmCommand) -> ToBackend {
    ToBackend::Cmd {
        id: CmdId(7),
        vm: vm(),
        timeout: Some(Millis(5000)),
        cmd,
    }
}

fn event(event: VmmEvent) -> FromBackend {
    FromBackend::Event {
        vm: vm(),
        epoch: Epoch(3),
        seq: 9,
        event,
    }
}

fn report() -> GuestReport {
    GuestReport {
        agent: AgentHello {
            proto: 1,
            version: "0.1.0".into(),
            boot_id: "b".into(),
        },
        arch: Arch::X86_64,
        kernel: "6.18".into(),
        hostname: "web-1".into(),
        machine_id: "m".into(),
        uptime_ms: 12,
        cpus: 2,
        memory: MiB(2048),
        nics: vec![NicReport {
            name: "eth0".into(),
            mac: Mac::new([2, 0, 0, 0, 0, 1]),
            addresses: vec!["10.0.2.15".into()],
        }],
        disk_serials: vec!["root".into()],
        smbios_uuid: None,
        login: Some("debian".parse().unwrap()),
        activity: Some(GuestActivity {
            logged_in: true,
            inhibited: false,
        }),
    }
}

fn to_backend() -> Vec<ToBackend> {
    let exec = ExecRequest {
        argv: vec!["true".into()],
        env: [("A".into(), "b".into())].into(),
        cwd: None,
        user: Some("root".into()),
        pty: Some(PtySize { cols: 80, rows: 24 }),
    };
    let open = |kind| VmmCommand::OpenStream {
        stream: StreamId(4),
        kind,
    };
    let mut messages = vec![
        ToBackend::Hello {
            proto: PROTO,
            client: ClientRole::Controller,
        },
        ToBackend::Fetch {
            incarnation: incarnation(),
            what: Fetch::Stream(StreamId(4)),
        },
        ToBackend::Fetch {
            incarnation: incarnation(),
            what: Fetch::Guest { conn: 3 },
        },
        ToBackend::GuestPolicy(GuestPolicy {
            incarnation: incarnation(),
            self_enabled: true,
            budget: GuestBudget::default(),
        }),
    ];
    messages.extend(
        [
            VmmCommand::Bringup,
            VmmCommand::Probe,
            VmmCommand::Pause,
            VmmCommand::Resume,
            VmmCommand::SetPaused {
                incarnation: incarnation(),
                paused: true,
            },
            VmmCommand::RetryDisk {
                incarnation: incarnation(),
                disk: "disk-data".parse().unwrap(),
            },
            VmmCommand::Reset,
            VmmCommand::Stop(StopMode::Acpi),
            VmmCommand::Stop(StopMode::Quit),
            open(StreamKind::Serial {
                port: 0,
                replay: 4096,
            }),
            open(StreamKind::Exec(exec)),
            open(StreamKind::Connect { port: 22 }),
            VmmCommand::CloseStream {
                stream: StreamId(4),
            },
            VmmCommand::QueryStats,
            VmmCommand::GrowDisk {
                disk: "disk-root".parse().unwrap(),
                size: GiB(20),
            },
            VmmCommand::Cancel { cmd: CmdId(6) },
            VmmCommand::Agent(AgentCommand::Shutdown { reboot: false }),
            VmmCommand::Agent(AgentCommand::ShutdownIfUnused),
            VmmCommand::Agent(AgentCommand::Report),
            VmmCommand::Agent(AgentCommand::Processes),
        ]
        .map(command),
    );
    messages
}

fn from_backend() -> Vec<FromBackend> {
    let ack = |result| FromBackend::Ack {
        id: CmdId(7),
        result,
    };
    let observed = Observed {
        vmm_version: Some(SemVer::new(11, 1, 2)),
        machine: Some("pc-q35-11.1".parse().unwrap()),
        devices: vec!["disk-root".parse().unwrap()],
        caps: [Cap::Pause].into(),
        console_lost_bytes: [(StreamId(4), 12)].into(),
        ..Observed::new(
            RunState::Paused {
                reason: PauseReason::User,
            },
            incarnation(),
        )
    };
    vec![
        FromBackend::Hello(EndpointHello {
            proto: PROTO,
            endpoint: "roost-vmm-proxy 0.1.0".into(),
            backend: "qemu".parse().unwrap(),
            hosting: Hosting::PerVmProxy,
            vm: vm(),
            generation: Generation(2),
            incarnation: incarnation(),
            caps: [Cap::BootUefi, Cap::Pause].into(),
        }),
        ack(Ok(Ack::Done)),
        ack(Ok(Ack::Stream(StreamId(4)))),
        ack(Ok(Ack::Stats(VmStats::default()))),
        ack(Ok(Ack::Processes(roost_types::ProcessSnapshot {
            boot_id: "boot".into(),
            uptime_ms: 5200,
            truncated: false,
            processes: vec![roost_types::GuestProcess {
                pid: 2,
                ppid: 1,
                uid: 0,
                name: "init".into(),
                start_ticks: 10,
                cpu_usec: 2000,
                rss_bytes: 4096,
            }],
        }))),
        ack(Err(BackendError::timeout(Phase::Stop))),
        ack(Err(BackendError::unsupported(Cap::Reset))),
        ack(Err(BackendError::agent_refused(
            AgentRefusal::NotFound,
            "no",
        ))),
        ack(Err(BackendError::native(NativeError {
            system: "qmp".into(),
            class: "GenericError".into(),
            description: "no".into(),
        }))),
        event(VmmEvent::Observed(observed)),
        event(VmmEvent::State(RunState::Unknown)),
        event(VmmEvent::Hint(Hint::GuestPanicked { info: None })),
        event(VmmEvent::Exited {
            cause: StopCause::Indistinguishable(
                [StopCauseKind::GuestPanic, StopCauseKind::GuestReset].into(),
            ),
        }),
        event(VmmEvent::ControlLost {
            reason: CloseReason::Io("reset".into()),
        }),
        event(VmmEvent::Agent(AgentEvent::report(report()))),
        event(VmmEvent::Agent(AgentEvent::lost("sidecar"))),
        event(VmmEvent::Ports(PortEvent::Watched)),
        event(VmmEvent::Ports(PortEvent::Used)),
        event(VmmEvent::Ports(PortEvent::UsedBefore)),
        FromBackend::GuestRequest { conn: 3 },
        FromBackend::GuestRefused(GuestRefused::new(
            GuestRefusal::OverBudget,
            "GET",
            "/v1/self",
            5,
        )),
        FromBackend::Closing {
            reason: CloseReason::Refused,
        },
    ]
}

fn survives<M: Message + PartialEq + std::fmt::Debug>(messages: Vec<M>) {
    let mut decoder = FrameDecoder::default();
    for message in &messages {
        decoder.push(&encode(message).unwrap());
    }
    for message in &messages {
        let decoded = decoder.take().unwrap().unwrap();
        assert_eq!(decoded.message().unwrap().as_ref(), Some(message));
    }
    assert_eq!(decoder.take(), Ok(None));
}

#[test]
fn every_message_survives_its_frame() {
    survives(to_backend());
    survives(from_backend());
}

#[test]
fn proxy_messages_round_trip() {
    fn samples<M: Message>(messages: &[M]) -> Vec<Sample> {
        let values = messages.iter().map(|m| serde_json::to_value(m).unwrap());
        let title = |value: &Value| {
            let inner = ["cmd", "event"].map(|part| value["c"][part]["t"].as_str());
            let words = [value["t"].as_str(), inner[0], inner[1]];
            words.into_iter().flatten().collect::<Vec<_>>().join(" ")
        };
        values
            .map(|value| Sample::new(title(&value), value))
            .collect()
    }
    forms!("to-proxy").check(&samples(&to_backend()), again::<ToBackend>);
    forms!("from-proxy").check(&samples(&from_backend()), again::<FromBackend>);
}

#[test]
fn process_samples_are_bounded_even_from_an_untrusted_proxy() {
    use roost_types::{GuestProcess, ProcessSnapshot};
    let process = GuestProcess {
        pid: u32::MAX,
        ppid: u32::MAX,
        uid: u32::MAX,
        name: "\n".repeat(32),
        start_ticks: u64::MAX,
        cpu_usec: u64::MAX,
        rss_bytes: u64::MAX,
    };
    let mut sample = ProcessSnapshot {
        boot_id: "b".repeat(64),
        uptime_ms: u64::MAX,
        truncated: true,
        processes: vec![process.clone(); ProcessSnapshot::MAX],
    };
    let receive = |sample| {
        let ack = FromBackend::Ack {
            id: CmdId(7),
            result: Ok(Ack::Processes(sample)),
        };
        decode(&encode(&ack).unwrap())
            .unwrap()
            .unwrap()
            .message::<FromBackend>()
    };
    let Some(FromBackend::Ack {
        result: Ok(Ack::Processes(clean)),
        ..
    }) = receive(sample.clone()).unwrap()
    else {
        panic!("missing process sample");
    };
    assert_eq!(clean.processes[0].name, "?".repeat(32));
    sample.processes.push(process);
    assert!(receive(sample.clone()).is_err());
    sample.processes.clear();
    sample.boot_id = "\u{1b}boot".into();
    assert!(receive(sample).is_err());
}

#[test]
fn the_layout_is_fixed() {
    let bytes = encode(&FromBackend::GuestRequest { conn: 3 }).unwrap();
    let body = br#"{"t":"guest_request","c":{"conn":3}}"#;
    assert_eq!(bytes[..HEADER_LEN], [0, 0, 0, body.len() as u8, 0, 0, 0, 0]);
    assert_eq!(&bytes[HEADER_LEN..], body);
}

#[test]
fn oversized_frames_are_refused_from_their_header_alone() {
    let too_long = ((MAX_BODY + 1) as u32).to_be_bytes();
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&too_long);
    assert_eq!(decode(&header), Err(FrameError::TooLarge));

    let huge = command(VmmCommand::OpenStream {
        stream: StreamId(1),
        kind: StreamKind::Exec(ExecRequest {
            argv: vec!["x".repeat(MAX_BODY)],
            env: Default::default(),
            cwd: None,
            user: None,
            pty: None,
        }),
    });
    assert_eq!(encode(&huge), Err(FrameError::TooLarge));
}

#[test]
fn a_client_fetches_exactly_what_was_offered() {
    let offers: Vec<_> = from_backend()
        .iter()
        .filter_map(FromBackend::offer)
        .collect();
    let [stream, guest] = offers[..] else {
        panic!("{offers:?}");
    };
    assert_eq!(stream, Fetch::Stream(StreamId(4)));
    assert_eq!(guest, Fetch::Guest { conn: 3 });
}

#[test]
fn messages_of_a_newer_release_are_recognised_as_unknown() {
    let read = |body: Value| {
        decode(&frame(0, &body))
            .unwrap()
            .unwrap()
            .message::<FromBackend>()
            .unwrap()
            .unwrap()
    };
    let unknown = json!({ "t": "teleported", "c": { "to": [1, 2] } });
    assert_eq!(read(unknown.clone()), FromBackend::Unknown);

    let as_event = |event: Value| json!({ "t": "event", "c": { "vm": vm(), "epoch": 3, "seq": 9, "event": event } });
    assert_eq!(read(as_event(unknown.clone())), event(VmmEvent::Unknown));
    assert_eq!(
        read(as_event(json!({ "t": "hint", "c": unknown }))),
        event(VmmEvent::Hint(Hint::Unknown))
    );
    assert_eq!(
        read(as_event(json!({ "t": "state", "c": unknown }))),
        event(VmmEvent::State(RunState::Unknown))
    );
    assert_eq!(
        read(as_event(
            json!({ "t": "state", "c": { "t": "stopping", "c": { "mode": "hibernate" } } })
        )),
        event(VmmEvent::State(RunState::Stopping {
            mode: StopMode::Unknown
        }))
    );

    let as_ack = |error: Value| json!({ "t": "ack", "c": { "id": 7, "result": { "Err": error } } });
    for kind in [
        json!({ "t": "unsupported", "c": "snapshot.memory" }),
        json!({ "t": "unavailable", "c": { "cap": "stop.acpi", "why": { "license": "x" } } }),
        json!({ "t": "timeout", "c": "migrate" }),
    ] {
        let error =
            json!({ "kind": kind, "retry": { "t": "ask" }, "native": null, "message": "m" });
        let FromBackend::Ack {
            result: Err(error), ..
        } = read(as_ack(error))
        else {
            panic!("not an error");
        };
        assert_eq!(
            (error.kind, error.retry),
            (ErrorKind::Unknown, Retry::AfterProbe)
        );
    }

    let decoded = decode(&frame(9, &unknown)).unwrap().unwrap();
    assert_eq!(decoded.header.kind, FrameKind::Unknown(9));
    assert_eq!(decoded.message::<FromBackend>(), Ok(None));

    let newer =
        json!({ "t": "cmd", "c": { "id": 7, "vm": vm(), "timeout": 5000, "cmd": unknown } });
    let decoded = decode(&frame(0, &newer)).unwrap().unwrap();
    assert_eq!(
        decoded.message::<ToBackend>(),
        Ok(Some(command(VmmCommand::Unknown)))
    );
}

#[test]
fn raw_vsock_never_crosses_the_control_socket() {
    let open = |kind| {
        command(VmmCommand::OpenStream {
            stream: StreamId(1),
            kind,
        })
    };
    assert_eq!(
        encode(&open(StreamKind::Vsock { port: 1000 })),
        Err(FrameError::Malformed)
    );
    let mut forged = serde_json::to_value(open(StreamKind::Connect { port: 1000 })).unwrap();
    forged["c"]["cmd"]["c"]["kind"]["t"] = "vsock".into();
    let decoded = decode(&frame(0, &forged)).unwrap().unwrap();
    assert_eq!(
        decoded.message::<ToBackend>(),
        Ok(Some(open(StreamKind::Unknown)))
    );
}

#[test]
fn text_from_a_hostile_proxy_is_cut_and_cleaned() {
    let long = format!("\x1b]0;{}", "x".repeat(5000));
    let nic = serde_json::to_value(&report().nics[0]).unwrap();
    let mut hostile = serde_json::to_value(report()).unwrap();
    for field in ["kernel", "hostname", "machine_id", "smbios_uuid"] {
        hostile[field] = long.clone().into();
    }
    hostile["agent"]["version"] = long.clone().into();
    hostile["nics"] = vec![nic; 1000].into();
    hostile["nics"][0]["name"] = long.clone().into();
    hostile["nics"][0]["addresses"] = [&long, "::1", "10.0.2.15/24", "", "192.0.2.1"].into();
    hostile["nics"][1]["addresses"] = vec!["2001:db8::1"; 1000].into();
    hostile["disk_serials"] = vec![long.clone(); 1000].into();
    let AgentEvent::Report(report) =
        serde_json::from_value(json!({ "t": "report", "c": hostile })).unwrap()
    else {
        panic!("not a report");
    };
    let nic = &report.nics[0];
    assert_eq!(report.nics.len(), MAX_AGENT_ITEMS);
    assert_eq!(nic.addresses, ["::1", "192.0.2.1"]);
    let addresses = report.nics.iter().map(|nic| nic.addresses.len());
    assert_eq!(addresses.sum::<usize>(), MAX_AGENT_ITEMS);
    assert_eq!(report.disk_serials.len(), MAX_AGENT_ITEMS);
    for text in [
        &report.kernel,
        &report.hostname,
        &report.machine_id,
        &report.agent.version,
        &nic.name,
        &report.disk_serials[0],
        report.smbios_uuid.as_ref().unwrap(),
    ] {
        assert_eq!(text.len(), MAX_AGENT_TEXT);
        assert!(!text.contains('\x1b'));
    }

    let mut error = serde_json::to_value(BackendError::refused("no")).unwrap();
    error["message"] = long.clone().into();
    let error: BackendError = serde_json::from_value(error).unwrap();
    assert_eq!(error.message.len(), MAX_TEXT);
    let hint: Hint =
        serde_json::from_value(json!({ "t": "vmm_fault", "c": { "detail": long } })).unwrap();
    assert!(matches!(hint, Hint::VmmFault { detail: Some(text) } if text.len() == MAX_TEXT));
}

/// The proxy hangs up on roostd when it has a frame that it cannot send.
#[test]
fn the_longest_report_of_a_guest_fits_into_a_frame() {
    // It takes two bytes in JSON.
    let text = || "\"".repeat(MAX_BODY / 100);
    let mut longest = report();
    let nic = NicReport {
        name: text(),
        addresses: vec!["2001:db8:ffff:ffff:ffff:ffff:ffff:ffff".into(); 1000],
        ..longest.nics[0].clone()
    };
    longest.nics = vec![nic; 1000];
    longest.disk_serials = vec![text(); 1000];
    for field in [
        &mut longest.agent.version,
        &mut longest.agent.boot_id,
        &mut longest.kernel,
        &mut longest.hostname,
        &mut longest.machine_id,
    ] {
        *field = text();
    }
    let report = event(VmmEvent::Agent(AgentEvent::report(longest)));
    assert!(encode(&report).unwrap().len() < MAX_BODY / 4);
}

#[test]
fn lists_from_a_hostile_proxy_are_cut() {
    let mut hostile =
        serde_json::to_value(Observed::new(RunState::Running, incarnation())).unwrap();
    hostile["devices"] = vec!["disk-root"; 1 << 16].into();
    let lost = (0..1 << 16).map(|stream| (stream.to_string(), json!(1)));
    hostile["console_lost_bytes"] = Value::Object(lost.collect());
    let observed: Observed = serde_json::from_value(hostile).unwrap();
    assert_eq!(observed.devices.len(), MAX_ITEMS);
    assert_eq!(observed.console_lost_bytes.len(), MAX_ITEMS);
}

#[test]
fn a_refused_request_reports_no_secret_from_its_query() {
    let refused = GuestRefused::new(GuestRefusal::Malformed, "GET", "/v1/vms?token=abc", 1);
    assert_eq!(refused.path_prefix, "/v1/vms");
    let refused = GuestRefused::new(
        GuestRefusal::Malformed,
        &"G".repeat(99),
        &"/x".repeat(999),
        1,
    );
    assert!(refused.method.len() <= 16 && refused.path_prefix.len() <= 128);
}

#[test]
fn vmctl_can_only_do_what_a_start_and_a_stop_need() {
    let open = VmmCommand::OpenStream {
        stream: StreamId(1),
        kind: StreamKind::Serial { port: 0, replay: 0 },
    };
    for (command, allowed) in [
        (VmmCommand::Bringup, true),
        (
            VmmCommand::GrowDisk {
                disk: "disk-root".parse().unwrap(),
                size: GiB(20),
            },
            true,
        ),
        (VmmCommand::Stop(StopMode::Quit), true),
        (
            VmmCommand::Agent(AgentCommand::Shutdown { reboot: false }),
            true,
        ),
        (
            VmmCommand::Agent(AgentCommand::Shutdown { reboot: true }),
            false,
        ),
        (VmmCommand::Agent(AgentCommand::ShutdownIfUnused), false),
        (VmmCommand::Agent(AgentCommand::Report), false),
        (VmmCommand::Agent(AgentCommand::Processes), false),
        (VmmCommand::Pause, false),
        (VmmCommand::Reset, false),
        (open, false),
        (VmmCommand::Unknown, false),
    ] {
        assert_eq!(ClientRole::Vmctl.may(&command), allowed, "{command:?}");
        assert!(ClientRole::Controller.may(&command));
        assert!(!ClientRole::Unknown.may(&command));
    }
}

#[test]
fn two_controllers_do_not_share_command_ids() {
    let mut first = CmdIds::starting_at(u64::MAX - 1);
    let mut second = CmdIds::starting_at(17);
    let ids: Vec<_> = (0..3)
        .flat_map(|_| [first.allocate(), second.allocate()])
        .collect();
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}

/// A valid message with one part replaced, which reaches further into the parser than noise does.
fn mangled(text: String, at: usize, with: &str) -> String {
    let positions: Vec<_> = text.char_indices().map(|(index, _)| index).collect();
    let at = positions[at % positions.len()];
    format!("{}{with}{}", &text[..at], &text[at..])
}

proptest! {
    #[test]
    fn garbage_never_panics(bytes in vec(any::<u8>(), 0..512)) {
        let mut decoder = FrameDecoder::default();
        decoder.push(&bytes);
        while let Ok(Some(decoded)) = decoder.take() {
            let _ = decoded.message::<FromBackend>();
            let _ = decoded.message::<ToBackend>();
        }
    }

    #[test]
    fn mangled_messages_never_panic(
        which in 0usize..64,
        at in 0usize..4096,
        with in "[\\[\\]{}\",:0-9a-z\\\\-]{1,6}",
    ) {
        let from = from_backend();
        let from = serde_json::to_string(&from[which % from.len()]).unwrap();
        let _ = serde_json::from_str::<FromBackend>(&mangled(from, at, &with));
        let to = to_backend();
        let to = serde_json::to_string(&to[which % to.len()]).unwrap();
        let _ = serde_json::from_str::<ToBackend>(&mangled(to, at, &with));
    }

    #[test]
    fn frames_survive_any_split(chunk in 1usize..200) {
        let messages = from_backend();
        let bytes: Vec<u8> = messages.iter().flat_map(|m| encode(m).unwrap()).collect();
        let mut decoder = FrameDecoder::default();
        let mut decoded = Vec::new();
        for part in bytes.chunks(chunk) {
            decoder.push(part);
            while let Some(frame) = decoder.take().unwrap() {
                decoded.push(frame.message::<FromBackend>().unwrap().unwrap());
            }
        }
        prop_assert_eq!(decoded, messages);
    }
}
