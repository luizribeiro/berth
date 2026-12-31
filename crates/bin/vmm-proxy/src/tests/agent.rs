use roost_agent_proto::{
    AGENT_CONTROL_PORT, AGENT_STREAM_PORT, AgentError, AgentErrorCode, AgentHello, ApiKey, Frame,
    FrameDecoder, FrameKind, FromAgent, MAX_FRAME, StreamAnswer, StreamControl, StreamOpen,
    ToAgent, encode, encode_message,
};
use roost_host::ctl::CtlStream;
use roost_types::{ExecRequest, GuestReport, MiB, PtySize};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, AgentRefusal, BackendError, ErrorKind, ExecDecoder, ExecFrame,
    Hint, MAX_AGENT_TEXT, StopMode, StreamKind, VmmCommand, encode_exec,
};
use serde::{Serialize, de::DeserializeOwned};

use super::*;

/// The guest's end of a stream, which speaks the agent's protocol, or something else.
pub struct Guest {
    stream: UnixStream,
    decoder: FrameDecoder,
}

impl Guest {
    fn new(stream: UnixStream) -> Self {
        let decoder = FrameDecoder::default();
        Self { stream, decoder }
    }

    async fn next(&mut self) -> Option<Frame> {
        within(async {
            loop {
                if let Some(frame) = self.decoder.take().unwrap() {
                    return Some(frame);
                }
                let mut buffer = [0; 4096];
                match self.stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => return None,
                    Ok(count) => self.decoder.push(&buffer[..count]),
                }
            }
        })
        .await
    }

    async fn hear<T: DeserializeOwned>(&mut self) -> T {
        self.next().await.unwrap().message().unwrap()
    }

    async fn say(&mut self, message: &impl Serialize) {
        self.write(&encode_message(message).unwrap()).await;
    }

    async fn data(&mut self, kind: FrameKind, data: &[u8]) {
        self.write(&encode(kind, data).unwrap()).await;
    }

    async fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }
}

fn hello() -> AgentHello {
    AgentHello {
        proto: 1,
        version: "1.2.3".into(),
        boot_id: "boot".into(),
    }
}

fn report() -> GuestReport {
    GuestReport {
        agent: hello(),
        arch: Arch::X86_64,
        kernel: "k".repeat(5000),
        hostname: "web\u{1b}[31m".into(),
        machine_id: String::new(),
        uptime_ms: 5,
        cpus: 1,
        memory: MiB(512),
        nics: Vec::new(),
        disk_serials: Vec::new(),
        smbios_uuid: None,
        login: None,
        activity: None,
    }
}

impl Rig {
    /// The guest's end of the next connection to the agent.
    async fn dialled(&mut self, wanted: u32) -> Guest {
        loop {
            let (port, stream) = self.vmm().sidecar.as_ref().unwrap().accept().await;
            if port == wanted {
                return Guest::new(stream);
            }
        }
    }

    /// The agent's end of the control connection, and what the host tells the agent alone.
    pub async fn agent(&mut self) -> (Guest, ApiKey) {
        let mut guest = self.dialled(AGENT_CONTROL_PORT).await;
        guest.say(&FromAgent::Hello(hello())).await;
        let ToAgent::Hello {
            incarnation,
            api_key,
            ..
        } = guest.hear().await
        else {
            panic!("the host does not say hello");
        };
        assert_eq!(incarnation, self.incarnation());
        guest.say(&FromAgent::Done).await;
        (guest, api_key)
    }
}

/// A running VM, a client and the guest's end of the agent's control connection.
struct Scene {
    rig: Rig,
    _proxy: Proxy,
    client: CtlClient,
    events: CtlEvents,
}

impl Scene {
    async fn new() -> Self {
        let (rig, proxy) = Rig::started().await;
        let (client, mut events) = rig.connect().await;
        client.command(VmmCommand::Bringup, COMMAND).await.unwrap();
        state(&mut events, &RunState::Running).await;
        Self {
            rig,
            _proxy: proxy,
            client,
            events,
        }
    }

    async fn dialled(&mut self, wanted: u32) -> Guest {
        self.rig.dialled(wanted).await
    }

    async fn agent(&mut self) -> Guest {
        self.rig.agent().await.0
    }

    /// The agent of a guest that is up, which has told what it is asked first.
    async fn ready_agent(&mut self) -> Guest {
        let mut guest = self.agent().await;
        guest.say(&FromAgent::Ready).await;
        let ready = loop {
            match self.agent_event().await {
                AgentEvent::Connected { .. } | AgentEvent::Lost { .. } => {}
                event => break event,
            }
        };
        assert_eq!(ready, AgentEvent::ready("1.2.3", "boot"));
        assert_eq!(guest.hear::<ToAgent>().await, ToAgent::Report);
        guest.say(&FromAgent::Report(Box::new(report()))).await;
        let AgentEvent::Report(_) = self.agent_event().await else {
            panic!("no report");
        };
        guest
    }

    async fn agent_event(&mut self) -> AgentEvent {
        event(&mut self.events, |event| match event {
            CtlEvent::Event(VmmEvent::Agent(event)) => Some(event),
            _ => None,
        })
        .await
    }
}

fn agent(command: AgentCommand) -> VmmCommand {
    VmmCommand::Agent(command)
}

#[tokio::test]
async fn process_names_are_bounded_and_a_guest_can_decline_the_request() {
    local(async {
        let mut scene = Scene::new().await;
        let mut guest = scene.ready_agent().await;
        let client = scene.client.clone();
        tokio::time::pause();
        let ask = || client.command(agent(AgentCommand::Processes), COMMAND);
        let reply = async {
            assert_eq!(guest.hear::<ToAgent>().await, ToAgent::Processes);
            let duplicate = ask().await.unwrap_err();
            assert!(matches!(duplicate.kind, ErrorKind::ResourceExhausted(_)));
            let mut name = String::from("\u{1b}hello");
            name.push_str(&"x".repeat(300));
            guest
                .say(&FromAgent::Processes(roost_types::ProcessSnapshot {
                    boot_id: "boot".into(),
                    uptime_ms: 5200,
                    truncated: false,
                    processes: vec![roost_types::GuestProcess {
                        pid: 2,
                        ppid: 1,
                        uid: 0,
                        name,
                        start_ticks: 10,
                        cpu_usec: 2000,
                        rss_bytes: 4096,
                    }],
                }))
                .await;
        };
        let Ok(Ack::Processes(snapshot)) = tokio::join!(ask(), reply).0 else {
            panic!("the snapshot did not reach the caller");
        };
        let name = &snapshot.processes[0].name;
        assert_eq!(name.len(), 32);
        assert!(name.starts_with("?hello"));
        let too_soon = ask().await.unwrap_err();
        assert!(matches!(too_soon.kind, ErrorKind::ResourceExhausted(_)));
        tokio::time::advance(Duration::from_secs(1)).await;
        let refuse = async {
            assert_eq!(guest.hear::<ToAgent>().await, ToAgent::Processes);
            guest
                .say(&FromAgent::Error(AgentError {
                    code: AgentErrorCode::Unsupported,
                    message: "unknown request".into(),
                }))
                .await;
        };
        assert!(tokio::join!(ask(), refuse).0.is_err());
    })
    .await;
}

#[tokio::test]
async fn the_agent_is_asked_and_its_answers_are_cleaned() {
    local(async {
        let mut scene = Scene::new().await;
        let mut guest = scene.ready_agent().await;

        let client = scene.client.clone();
        let asked = client.command(agent(AgentCommand::Report), COMMAND);
        let answered = async {
            assert_eq!(guest.hear::<ToAgent>().await, ToAgent::Report);
            guest.say(&FromAgent::Ready).await;
            // From a newer agent.
            guest
                .say(&serde_json::json!({"t": "mood", "c": "fine"}))
                .await;
            guest.say(&FromAgent::Report(Box::new(report()))).await;
        };
        assert_eq!(tokio::join!(asked, answered).0, Ok(Ack::Done));
        let AgentEvent::Report(report) = scene.agent_event().await else {
            panic!("no report");
        };
        assert_eq!(report.kernel.len(), MAX_AGENT_TEXT);
        assert!(!report.hostname.contains('\u{1b}'));

        let shutdown = agent(AgentCommand::Shutdown { reboot: false });
        let asked = client.command(shutdown, COMMAND);
        let answered = async {
            let question = guest.hear::<ToAgent>().await;
            assert_eq!(question, ToAgent::Shutdown { reboot: false });
            let error = AgentError {
                code: AgentErrorCode::Failed,
                message: "no\u{7}".into(),
            };
            guest.say(&FromAgent::Error(error)).await;
        };
        let refused = tokio::join!(asked, answered).0.unwrap_err();
        assert_eq!(refused.kind, ErrorKind::AgentRefused(AgentRefusal::Other));
        assert_eq!(refused.message, "the guest says: no ");

        let shutdown = agent(AgentCommand::ShutdownIfUnused);
        let asked = client.command(shutdown, COMMAND);
        let answered = async {
            let question = guest.hear::<ToAgent>().await;
            assert_eq!(question, ToAgent::ShutdownIfUnused);
            let error = AgentError {
                code: AgentErrorCode::InUse,
                message: "somebody is logged in".into(),
            };
            guest.say(&FromAgent::Error(error)).await;
        };
        let refused = tokio::join!(asked, answered).0.unwrap_err();
        assert_eq!(refused.kind, ErrorKind::AgentRefused(AgentRefusal::InUse));
    })
    .await;
}

/// The stop ladder asks the agent also when roostd is down. If roostd is there, it hears of that.
#[tokio::test]
async fn roost_vmctl_reaches_the_agent_alone() {
    local(async {
        let mut scene = Scene::new().await;
        let mut guest = scene.agent().await;
        let (vmctl, _events) = scene.rig.connect_as(ClientRole::Vmctl).await;
        let shutdown = agent(AgentCommand::Shutdown { reboot: false });
        let asked = vmctl.command(shutdown, COMMAND);
        let answered = async {
            guest.hear::<ToAgent>().await;
            guest.say(&FromAgent::Done).await;
        };
        assert_eq!(tokio::join!(asked, answered).0, Ok(Ack::Done));
        // It hears later how the VMM ended, and that would look like the guest's own shutdown.
        let hint = event(&mut scene.events, |event| match event {
            CtlEvent::Event(VmmEvent::Hint(hint)) => Some(hint),
            _ => None,
        })
        .await;
        let mode = StopMode::Acpi;
        assert_eq!(hint, Hint::HostStop { mode });
    })
    .await;
}

#[tokio::test]
async fn a_guest_without_an_agent_is_no_reason_to_wait() {
    local(async {
        let scene = Scene::new().await;
        // Nobody takes the connection off the sidecar's hands.
        let started = Instant::now();
        let shutdown = agent(AgentCommand::Shutdown { reboot: false });
        let error = scene.client.command(shutdown, COMMAND).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::GuestUnresponsive);
        assert!(started.elapsed() < Duration::from_secs(5));
    })
    .await;
}

#[tokio::test]
async fn an_agent_that_restarts_is_lost_and_found() {
    local(async {
        let mut scene = Scene::new().await;
        drop(scene.ready_agent().await);
        assert!(matches!(scene.agent_event().await, AgentEvent::Lost { .. }));
        scene.ready_agent().await;
    })
    .await;
}

#[tokio::test]
async fn a_dead_sidecar_is_reported_and_the_vm_runs_on() {
    local(async {
        let mut scene = Scene::new().await;
        drop(scene.ready_agent().await);
        scene.rig.vmm().sidecar = None;
        let hint = event(&mut scene.events, |event| match event {
            CtlEvent::Event(VmmEvent::Hint(hint)) => Some(hint),
            _ => None,
        })
        .await;
        let role = "vsock".to_owned();
        assert_eq!(hint, Hint::SidecarExited { role, code: None });
        while !matches!(scene.agent_event().await, AgentEvent::Lost { reason } if reason.contains("sidecar")) {}

        let client = &scene.client;
        let error = client.command(agent(AgentCommand::Report), COMMAND).await;
        assert_eq!(error.unwrap_err().kind, ErrorKind::GuestUnresponsive);
        let error = client.open_stream(StreamKind::Connect { port: 22 }).await;
        assert_eq!(error.unwrap_err().kind, ErrorKind::GuestUnresponsive);
        let paused = client.command(VmmCommand::Pause, COMMAND).await;
        assert_eq!(paused, Ok(Ack::Done));
    })
    .await;
}

/// An agent that was taken over, or a program that took its place.
#[tokio::test]
async fn hostile_agents_cost_only_their_connection() {
    local(async {
        let mut scene = Scene::new().await;
        let mut largest = encode(FrameKind::Json, &vec![b' '; MAX_FRAME - 1]).unwrap();
        largest.extend(encode(FrameKind::Json, b"{}").unwrap());
        for (name, bytes) in [
            ("garbage", vec![0xff; 100_000]),
            ("silence, then nonsense", b"GET / HTTP/1.1\r\n\r\n".to_vec()),
            ("the largest frame", largest),
            ("data", encode(FrameKind::Stdout, b"x").unwrap()),
            (
                "answers to nothing",
                encode_message(&FromAgent::Done).unwrap().repeat(100_000),
            ),
        ] {
            eprintln!("{name}");
            let mut guest = scene.agent().await;
            // Fails once the proxy has hung up.
            let _ = within(guest.stream.write_all(&bytes)).await;
            let _ = within(guest.stream.read_to_end(&mut Vec::new())).await;
        }
        let mut guest = scene.agent().await;
        // Many of the same are one.
        for _ in 0..10 {
            guest.say(&FromAgent::Ready).await;
        }
        while !matches!(scene.agent_event().await, AgentEvent::Ready { .. }) {}
        let paused = scene.client.command(VmmCommand::Pause, COMMAND).await;
        assert_eq!(paused, Ok(Ack::Done));
        let more = timeout(Duration::from_millis(200), scene.agent_event()).await;
        assert!(more.is_err(), "{more:?}");
    })
    .await;
}

struct Exec {
    stream: CtlStream,
    decoder: ExecDecoder,
}

impl Exec {
    async fn next(&mut self) -> Option<ExecFrame> {
        within(async {
            loop {
                if let Some(frame) = self.decoder.take().unwrap() {
                    return Some(frame);
                }
                let mut buffer = [0; 4096];
                match self.stream.read(&mut buffer).await.unwrap() {
                    0 => return None,
                    count => self.decoder.push(&buffer[..count]),
                }
            }
        })
        .await
    }

    async fn control(&mut self) -> StreamControl {
        let frame = self.next().await.unwrap();
        assert_eq!(frame.channel, 3);
        serde_json::from_slice(&frame.payload).unwrap()
    }

    async fn write(&mut self, channel: u8, payload: &[u8]) {
        let frame = encode_exec(channel, payload).unwrap();
        self.stream.write_all(&frame).await.unwrap();
    }
}

fn exec() -> ExecRequest {
    ExecRequest {
        argv: vec!["sh".into()],
        env: BTreeMap::new(),
        cwd: None,
        user: None,
        pty: Some(PtySize { cols: 80, rows: 24 }),
    }
}

async fn open_exec(scene: &mut Scene) -> (Exec, Guest) {
    let client = scene.client.clone();
    let open = client.open_stream(StreamKind::Exec(exec()));
    let answer = async {
        let mut guest = scene.dialled(AGENT_STREAM_PORT).await;
        assert_eq!(guest.hear::<StreamOpen>().await, StreamOpen::Exec(exec()));
        guest.say(&StreamAnswer::Open).await;
        guest
    };
    let (stream, guest) = tokio::join!(open, answer);
    let decoder = ExecDecoder::default();
    let stream = stream.unwrap();
    (Exec { stream, decoder }, guest)
}

async fn open_port(scene: &mut Scene) -> (CtlStream, Guest) {
    let client = scene.client.clone();
    let open = client.open_stream(StreamKind::Connect { port: 22 });
    let answer = async {
        let mut guest = scene.dialled(AGENT_STREAM_PORT).await;
        let open = guest.hear::<StreamOpen>().await;
        assert_eq!(open, StreamOpen::Connect { port: 22 });
        guest.say(&StreamAnswer::Open).await;
        guest
    };
    let (stream, guest) = tokio::join!(open, answer);
    (stream.unwrap(), guest)
}

#[tokio::test]
async fn a_command_runs_in_the_guest() {
    local(async {
        let mut scene = Scene::new().await;
        let (mut exec, mut guest) = open_exec(&mut scene).await;
        guest.say(&StreamControl::Started { pid: 7 }).await;
        assert_eq!(exec.control().await, StreamControl::Started { pid: 7 });

        exec.write(0, b"ls\n").await;
        let size = StreamControl::Resize(PtySize { cols: 1, rows: 2 });
        exec.write(3, &serde_json::to_vec(&size).unwrap()).await;
        exec.write(3, br#"{"t":"mood","c":"fine"}"#).await;
        exec.write(3, br#"  {"t": "stdinEof"} "#).await;
        let typed = guest.next().await.unwrap();
        assert_eq!(
            (typed.kind, &typed.payload[..]),
            (FrameKind::Stdin, &b"ls\n"[..])
        );
        assert_eq!(guest.hear::<StreamControl>().await, size);
        let end = guest.next().await.unwrap();
        // Written again from what was understood.
        assert_eq!(end.payload, br#"{"t":"stdinEof"}"#);

        let large = vec![b'x'; 200_000];
        guest.data(FrameKind::Json, br#"{"t":"mood"}"#).await;
        guest.data(FrameKind::Stderr, b"oh").await;
        let write = guest.data(FrameKind::Stdout, &large);
        let read = async {
            let error = exec.next().await.unwrap();
            assert_eq!((error.channel, &error.payload[..]), (2, &b"oh"[..]));
            let mut output = Vec::new();
            while output.len() < large.len() {
                let frame = exec.next().await.unwrap();
                assert_eq!(frame.channel, 1);
                output.extend(frame.payload);
            }
            output
        };
        assert!(tokio::join!(write, read).1 == large);

        let exited = StreamControl::Exited {
            code: Some(3),
            signal: None,
        };
        guest.say(&exited).await;
        assert_eq!(exec.control().await, exited);
        assert_eq!(exec.next().await, None);
        assert!(guest.next().await.is_none());
    })
    .await;
}

#[tokio::test]
async fn roostd_hanging_up_ends_the_command() {
    local(async {
        let mut scene = Scene::new().await;
        let (exec, mut guest) = open_exec(&mut scene).await;
        drop(exec);
        assert!(guest.next().await.is_none());
    })
    .await;
}

#[tokio::test]
async fn a_guest_cannot_say_what_only_the_host_may() {
    local(async {
        let mut scene = Scene::new().await;
        for frame in [
            encode_message(&StreamControl::StdinEof).unwrap(),
            encode(FrameKind::Stdin, b"rm -rf").unwrap(),
            encode(FrameKind::Json, b"{}").unwrap(),
            vec![0xff; 8],
        ] {
            let (mut exec, mut guest) = open_exec(&mut scene).await;
            guest.write(&frame).await;
            assert_eq!(exec.next().await, None);
            let reason = stream_closed(&mut scene.events).await;
            assert!(matches!(reason, CloseReason::Protocol(_)), "{reason:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn why_a_stream_did_not_open_is_passed_on() {
    local(async {
        let mut scene = Scene::new().await;
        let client = scene.client.clone();
        for (code, refusal) in [
            (AgentErrorCode::NotFound, AgentRefusal::NotFound),
            (AgentErrorCode::PermissionDenied, AgentRefusal::NotAllowed),
            (AgentErrorCode::Refused, AgentRefusal::NotAllowed),
            (AgentErrorCode::ConnectionRefused, AgentRefusal::Other),
        ] {
            let open = client.open_stream(StreamKind::Connect { port: 80 });
            let answer = async {
                let mut guest = scene.dialled(AGENT_STREAM_PORT).await;
                guest.hear::<StreamOpen>().await;
                let message = "nobody listens".into();
                let error = AgentError { code, message };
                guest.say(&StreamAnswer::Error(error)).await;
            };
            let error = tokio::join!(open, answer).0.unwrap_err();
            let refused = BackendError::agent_refused(refusal, "the guest says: nobody listens");
            assert_eq!(error, refused);
        }

        let open = client.open_stream(StreamKind::Connect { port: 80 });
        let answer = async {
            let mut guest = scene.dialled(AGENT_STREAM_PORT).await;
            guest.hear::<StreamOpen>().await;
            guest.data(FrameKind::Json, br#"{"t":"later"}"#).await;
        };
        let error = tokio::join!(open, answer).0.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AgentRefused(AgentRefusal::Other));
    })
    .await;
}

#[tokio::test]
async fn a_port_is_carried_with_the_end_of_each_direction() {
    local(async {
        let mut scene = Scene::new().await;
        let (mut stream, mut guest) = open_port(&mut scene).await;
        stream.write_all(b"SSH-2.0").await.unwrap();
        stream.shutdown().await.unwrap();
        assert_eq!(guest.next().await.unwrap().payload, b"SSH-2.0");
        assert_eq!(guest.hear::<StreamControl>().await, StreamControl::StdinEof);
        guest.data(FrameKind::Json, br#"{"t":"mood"}"#).await;
        guest.data(FrameKind::Stdout, b"bye").await;
        guest.say(&StreamControl::StdinEof).await;
        let mut answer = Vec::new();
        within(stream.read_to_end(&mut answer)).await.unwrap();
        assert_eq!(answer, b"bye");
        assert!(guest.next().await.is_none());
    })
    .await;
}

/// The other side may never say that it is done.
#[tokio::test]
async fn a_port_that_nobody_wants_any_more_is_closed() {
    local(async {
        let mut scene = Scene::new().await;
        let (stream, mut guest) = open_port(&mut scene).await;
        drop(stream);
        assert_eq!(guest.hear::<StreamControl>().await, StreamControl::StdinEof);
        assert!(guest.next().await.is_none());
    })
    .await;
}

/// What it sent is stuck, so reading more of that would never tell that it has left.
#[tokio::test]
async fn a_client_that_leaves_while_the_guest_does_not_read_is_noticed() {
    local(async {
        let mut scene = Scene::new().await;
        let (mut exec, _command) = open_exec(&mut scene).await;
        let input = encode_exec(0, &[b'x'; 4096]).unwrap();
        fill(&mut exec.stream, &input).await;
        drop(exec);
        let reason = stream_closed(&mut scene.events).await;
        assert_eq!(reason, CloseReason::Requested);

        let (mut port, _service) = open_port(&mut scene).await;
        fill(&mut port, &[b'x'; 4096]).await;
        drop(port);
        let reason = stream_closed(&mut scene.events).await;
        assert_eq!(reason, CloseReason::Requested);
    })
    .await;
}

/// A shortage passes, and must not cost the VM its agent.
#[tokio::test]
async fn a_sidecar_without_room_is_not_a_dead_one() {
    local(async {
        let mut scene = Scene::new().await;
        drop(scene.agent().await);
        let sidecar = scene.rig.vmm().sidecar.take().unwrap();
        // Room for one connection that nobody has accepted.
        rustix::net::listen(&sidecar.0, 0).unwrap();
        let path = scene
            .rig
            .paths()
            .vm_socket(&scene.rig.vm, SocketFile::VsockBase);
        let mut waiting = Vec::new();
        while let Ok(stream) = UnixStream::connect(&path).await {
            waiting.push(stream);
        }
        sleep(Duration::from_secs(3)).await;
        while timeout(Duration::from_millis(10), sidecar.0.accept())
            .await
            .is_ok()
        {}
        rustix::net::listen(&sidecar.0, 128).unwrap();
        scene.rig.vmm().sidecar = Some(sidecar);
        scene.ready_agent().await;
    })
    .await;
}

/// Only what it says without being asked counts.
#[tokio::test]
async fn an_agent_may_answer_as_often_as_it_is_asked() {
    local(async {
        let mut scene = Scene::new().await;
        let mut guest = scene.agent().await;
        let client = scene.client.clone();
        for _ in 0..100 {
            let asked = client.command(agent(AgentCommand::Report), COMMAND);
            let answered = async {
                guest.hear::<ToAgent>().await;
                guest.say(&FromAgent::Report(Box::new(report()))).await;
            };
            assert_eq!(tokio::join!(asked, answered).0, Ok(Ack::Done));
        }
    })
    .await;
}
