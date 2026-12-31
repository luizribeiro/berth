use std::{sync::Arc, time::Duration};

use roost_agent_proto::{AgentHello, FrameKind, FromAgent, PROTO, ToAgent};
use roost_translate::AgentCall;
use roost_types::Incarnation;
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, BackendError, BudgetMeter, GuestBudget, Hint, MAX_AGENT_TEXT,
    MAX_PENDING, clean,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};

use super::wire::{Frames, WireError, refused, send};
use crate::{
    clock::Clock,
    guest::Door,
    hub::Notice,
    sockets::{DialError, VsockPort},
};

/// For a guest that has an agent to say hello, and for each answer.
const ANSWER_TIME: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_millis(250);
/// While the guest boots, and later when it seems to have no agent.
const MAX_RETRY: Duration = Duration::from_secs(5);
/// After a connection that did not go well.
const PENALTY: Duration = Duration::from_secs(1);
/// How often an agent is asked for news of its guest, which also tells whether it still answers.
const REPORT_EVERY: Duration = Duration::from_secs(30);
/// It listens from before the VMM starts, so it is gone when it does not answer this often.
// Darwin also returns ECONNREFUSED for a full listen queue. Allow one full retry interval.
const SIDECAR_TRIES: u32 = if cfg!(target_os = "macos") {
    (MAX_RETRY.as_millis() / FIRST_RETRY.as_millis()) as u32 + 1
} else {
    4
};
/// For what the agent says without being asked.
const REMARKS: GuestBudget = GuestBudget {
    requests_per_second: 5,
    burst: 20,
    concurrent: 1,
};

pub struct Request {
    pub call: AgentCall,
    pub command: AgentCommand,
}

pub struct Agent(mpsc::Sender<Request>);

impl Agent {
    pub fn new() -> (Self, mpsc::Receiver<Request>) {
        let (requests, receiver) = mpsc::channel(MAX_PENDING);
        (Self(requests), receiver)
    }

    /// Whether it will be answered.
    pub fn ask(&self, request: Request) -> bool {
        self.0.try_send(request).is_ok()
    }
}

/// Keeps a connection to the agent for as long as the VM runs, whether roostd is there or not.
#[doc(alias = "agent.recovery")]
pub async fn run(
    port: VsockPort,
    incarnation: Incarnation,
    clock: Clock,
    door: Arc<Door>,
    mut requests: mpsc::Receiver<Request>,
    notices: mpsc::Sender<Notice>,
) {
    let mut retry = FIRST_RETRY;
    let mut failures = 0;
    let mut losses = Losses::default();
    loop {
        match port.dial().await {
            Ok(stream) => {
                failures = 0;
                let (reader, writer) = stream.into_split();
                let mut talk = Talk {
                    frames: Frames::new(reader),
                    writer,
                    remarks: BudgetMeter::new(REMARKS, clock.now()),
                    clock,
                    phase: TalkPhase::New,
                    answers: false,
                    report_at: Instant::now() + REPORT_EVERY,
                };
                let end = talk.run(incarnation, &door, &mut requests, &notices).await;
                tracing::debug!(error = %end, "lost the guest's agent");
                if talk.phase == TalkPhase::Ready {
                    retry = FIRST_RETRY;
                }
                losses
                    .ended(&talk.phase, talk.answers, &end, &notices)
                    .await;
                retry = retry.max(PENALTY);
            }
            Err(DialError::NoGuest) => {
                failures = 0;
                losses.nobody_listens(&notices).await;
            }
            Err(DialError::Busy) => {}
            Err(DialError::NoSidecar) => {
                failures += 1;
                if failures >= SIDECAR_TRIES {
                    break;
                }
                retry = FIRST_RETRY;
            }
        }
        let reason = "the guest's agent does not answer";
        refuse(&mut requests, &notices, reason, Some(retry)).await;
        retry = (retry * 2).min(MAX_RETRY);
    }
    // A new sidecar could not take over: the VMM has lost the connection to the old one.
    let role = "vsock".to_owned();
    let hint = Hint::SidecarExited { role, code: None };
    let reason = "the vsock sidecar ended, so the guest cannot be reached until the VM restarts";
    let _ = notices.send(Notice::Hint(hint)).await;
    let _ = notices.send(Notice::Agent(AgentEvent::lost(reason))).await;
    refuse(&mut requests, &notices, reason, None).await;
}

/// Tells of an agent that is gone, once for each reason.
#[derive(Default)]
struct Losses {
    /// It did not answer. It may only be slow, which the next connection tells.
    doubt: Option<WireError>,
    told: Option<String>,
}

impl Losses {
    async fn ended(
        &mut self,
        phase: &TalkPhase,
        answers: bool,
        end: &WireError,
        notices: &mpsc::Sender<Notice>,
    ) {
        if *phase != TalkPhase::New {
            self.told = None;
        }
        if answers {
            self.doubt = None;
        }
        if matches!(end, WireError::Silent) && self.doubt.is_none() {
            self.doubt = Some(WireError::Silent);
            return;
        }
        self.doubt = None;
        self.tell(end, notices).await;
    }

    async fn nobody_listens(&mut self, notices: &mpsc::Sender<Notice>) {
        if let Some(doubt) = self.doubt.take() {
            self.tell(&doubt, notices).await;
        }
    }

    async fn tell(&mut self, why: &WireError, notices: &mpsc::Sender<Notice>) {
        let why = why.to_string();
        if self.told.as_ref() != Some(&why) {
            let lost = AgentEvent::lost(&why);
            let _ = notices.send(Notice::Agent(lost)).await;
            self.told = Some(why);
        }
    }
}

/// Answers for an agent that is not there, for a while or for good.
async fn refuse(
    requests: &mut mpsc::Receiver<Request>,
    notices: &mpsc::Sender<Notice>,
    reason: &str,
    pause: Option<Duration>,
) {
    let answers = async {
        while let Some(request) = requests.recv().await {
            let error = BackendError::guest_unresponsive(reason);
            let _ = notices
                .send(Notice::AgentReply(request.call, Err(error)))
                .await;
        }
    };
    match pause {
        Some(pause) => {
            let _ = timeout(pause, async {
                answers.await;
                sleep(pause).await;
            })
            .await;
        }
        None => answers.await,
    }
}

struct Talk<R, W> {
    frames: Frames<R>,
    writer: W,
    remarks: BudgetMeter,
    clock: Clock,
    phase: TalkPhase,
    /// Whether it ever answered a question.
    answers: bool,
    /// When it is asked for news the next time. That does not wait until a guest is ready: whoever
    /// logs in to find out why it does not get there needs to know as whom.
    report_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TalkPhase {
    New,
    Greeted,
    /// The agent said that the guest is up.
    Ready,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Talk<R, W> {
    async fn run(
        &mut self,
        incarnation: Incarnation,
        door: &Door,
        requests: &mut mpsc::Receiver<Request>,
        notices: &mpsc::Sender<Notice>,
    ) -> WireError {
        let hello = match timeout(ANSWER_TIME, self.greet(incarnation, door)).await {
            Ok(Ok(hello)) => hello,
            Ok(Err(error)) => return error,
            Err(_) => return WireError::Silent,
        };
        self.phase = TalkPhase::Greeted;
        let connected = AgentEvent::connected(&hello.version);
        let _ = notices.send(Notice::Agent(connected)).await;
        loop {
            let result = tokio::select! {
                () = sleep_until(self.report_at) => {
                    self.report_at = Instant::now() + REPORT_EVERY;
                    // The report itself is a notice.
                    let (_, result) = self.ask(&hello, AgentCommand::Report, notices).await;
                    result
                }
                message = self.next() => match message {
                    Ok(FromAgent::Ready) => {
                        self.announce(&hello, notices).await;
                        Ok(())
                    }
                    // An answer to nothing.
                    Ok(_) => Err(WireError::Broken("an answer without a question".into())),
                    Err(error) => Err(error),
                },
                Some(Request { call, command }) = requests.recv() => {
                    let (reply, result) = self.ask(&hello, command, notices).await;
                    let _ = notices.send(Notice::AgentReply(call, reply)).await;
                    result
                }
            };
            if let Err(error) = result {
                return error;
            }
        }
    }

    async fn greet(
        &mut self,
        incarnation: Incarnation,
        door: &Door,
    ) -> Result<AgentHello, WireError> {
        let FromAgent::Hello(hello) = self.next().await? else {
            return Err(WireError::Broken(
                "the first message must be a hello".into(),
            ));
        };
        let greeting = ToAgent::Hello {
            proto: PROTO,
            incarnation,
            api_key: door.new_key(),
        };
        send(&mut self.writer, &greeting).await?;
        match self.next().await? {
            FromAgent::Done => Ok(hello),
            FromAgent::Error(error) => {
                Err(WireError::Broken(clean(&error.message, MAX_AGENT_TEXT)))
            }
            _ => Err(WireError::Broken("the hello was not answered".into())),
        }
    }

    async fn announce(&mut self, hello: &AgentHello, notices: &mpsc::Sender<Notice>) {
        if std::mem::replace(&mut self.phase, TalkPhase::Ready) != TalkPhase::Ready {
            self.report_at = Instant::now();
            let ready = AgentEvent::ready(&hello.version, &hello.boot_id);
            let _ = notices.send(Notice::Agent(ready)).await;
        }
    }

    /// The next message that this version knows.
    async fn next(&mut self) -> Result<FromAgent, WireError> {
        loop {
            let frame = self.frames.next().await?;
            if frame.kind != FrameKind::Json {
                return Err(WireError::Broken("data without a stream".into()));
            }
            let message = match frame.message() {
                Ok(message) => message,
                Err(error) => return Err(WireError::Broken(error.to_string())),
            };
            // Anything else is the one answer to a question, or ends the connection.
            let is_remark = matches!(message, FromAgent::Unknown | FromAgent::Ready);
            if is_remark && !self.remarks.spend(self.clock.now(), 1) {
                return Err(WireError::Broken("it says too much".into()));
            }
            if message != FromAgent::Unknown {
                return Ok(message);
            }
        }
    }

    /// The answers have no numbers, so after one that did not come in time the connection is useless.
    async fn ask(
        &mut self,
        hello: &AgentHello,
        command: AgentCommand,
        notices: &mpsc::Sender<Notice>,
    ) -> (Result<Ack, BackendError>, Result<(), WireError>) {
        let question = match command {
            AgentCommand::Shutdown { reboot } => ToAgent::Shutdown { reboot },
            AgentCommand::ShutdownIfUnused => ToAgent::ShutdownIfUnused,
            AgentCommand::Report => ToAgent::Report,
            AgentCommand::Processes => ToAgent::Processes,
            AgentCommand::SetMetadata(metadata) => ToAgent::Metadata(metadata),
            _ => {
                let error = BackendError::refused("this proxy does not know that command");
                return (Err(error), Ok(()));
            }
        };
        let asked = async {
            send(&mut self.writer, &question).await?;
            loop {
                match self.next().await? {
                    FromAgent::Ready => self.announce(hello, notices).await,
                    answer => return Ok(answer),
                }
            }
        };
        let answer = timeout(ANSWER_TIME, asked).await;
        let answer = answer.unwrap_or(Err(WireError::Silent));
        self.answers |= answer.is_ok();
        let error = match answer {
            Ok(FromAgent::Done) if !matches!(question, ToAgent::Report | ToAgent::Processes) => {
                return (Ok(Ack::Done), Ok(()));
            }
            Ok(FromAgent::Processes(snapshot)) if question == ToAgent::Processes => {
                return (Ok(Ack::Processes(snapshot)), Ok(()));
            }
            Ok(FromAgent::Report(report)) if question == ToAgent::Report => {
                let report = AgentEvent::report(*report);
                let _ = notices.send(Notice::Agent(report)).await;
                return (Ok(Ack::Done), Ok(()));
            }
            Ok(FromAgent::Error(error)) => return (Err(refused(&error)), Ok(())),
            Ok(_) => WireError::Broken("the wrong kind of answer".into()),
            Err(error) => error,
        };
        let reply = BackendError::guest_unresponsive(error.to_string());
        (Err(reply), Err(error))
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*, test_runner::TestRunner};
    use roost_agent_proto::{AgentError, AgentErrorCode, encode_message};
    use roost_types::{Arch, GuestReport, Mac, MiB, NicReport, UnixMillis};
    use roost_vmm_proto::MAX_AGENT_ITEMS;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{
            UnixListener,
            unix::{OwnedReadHalf, OwnedWriteHalf},
        },
        sync::watch,
    };

    use super::*;

    /// The guest's end of a connection.
    struct Guest {
        frames: Frames<OwnedReadHalf>,
        writer: OwnedWriteHalf,
    }

    impl Guest {
        async fn dialled(sidecar: &UnixListener) -> Self {
            let (stream, _) = sidecar.accept().await.unwrap();
            let (mut reader, writer) = stream.into_split();
            while reader.read_u8().await.unwrap() != b'\n' {}
            let mut guest = Self {
                frames: Frames::new(reader),
                writer,
            };
            guest.writer.write_all(b"OK 1\n").await.unwrap();
            guest
        }

        /// Of a guest that is up.
        async fn greets(sidecar: &UnixListener) -> Self {
            let mut guest = Self::begins(sidecar).await;
            guest.say(FromAgent::Ready).await;
            guest
        }

        /// One that is not ready yet.
        async fn begins(sidecar: &UnixListener) -> Self {
            let mut guest = Self::dialled(sidecar).await;
            guest.say(FromAgent::Hello(hello())).await;
            assert!(matches!(guest.hears().await, ToAgent::Hello { .. }));
            guest.say(FromAgent::Done).await;
            guest
        }

        async fn say(&mut self, message: FromAgent) {
            send(&mut self.writer, &message).await.unwrap();
        }

        async fn hears(&mut self) -> ToAgent {
            self.frames.next().await.unwrap().message().unwrap()
        }
    }

    fn hello() -> AgentHello {
        AgentHello {
            proto: 1,
            version: "1".into(),
            boot_id: "b".into(),
        }
    }

    fn door(clock: Clock, notices: &mpsc::Sender<Notice>) -> Door {
        let (_, policy) = watch::channel(None);
        Door::new(policy, clock, notices.clone())
    }

    #[tokio::test(start_paused = true)]
    async fn an_agent_that_hangs_is_lost_when_it_misses_twice() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock");
        let sidecar = UnixListener::bind(&socket).unwrap();
        let port = VsockPort { socket, port: 1 };
        let (notices, mut inbox) = mpsc::channel(32);
        let (_agent, requests) = Agent::new();
        let run_of_vm = Incarnation::new(UnixMillis(1), [1; 10]);
        let clock = Clock::start();
        let door = Arc::new(door(clock, &notices));
        tokio::spawn(run(port, run_of_vm, clock, door, requests, notices));
        let mut next = async || match inbox.recv().await {
            Some(Notice::Agent(event)) => event,
            _ => panic!("not about the agent"),
        };

        let mut guest = Guest::greets(&sidecar).await;
        let started = Instant::now();
        let up = [AgentEvent::connected("1"), AgentEvent::ready("1", "b")];
        assert_eq!([next().await, next().await], up);
        assert_eq!(guest.hears().await, ToAgent::Report);
        let mut news = report(hello());
        news.hostname = "web".into();
        guest.say(FromAgent::Report(Box::new(news.clone()))).await;
        assert_eq!(next().await, AgentEvent::report(news));
        assert_eq!(guest.hears().await, ToAgent::Report);
        assert!(started.elapsed() >= REPORT_EVERY);

        // It may have been busy, so it gets another chance.
        let mut guest = Guest::greets(&sidecar).await;
        assert_eq!([next().await, next().await], up);
        assert_eq!(guest.hears().await, ToAgent::Report);
        let lost = |why: WireError| AgentEvent::lost(&why.to_string());
        assert_eq!(next().await, lost(WireError::Silent));

        for _ in 0..3 {
            drop(Guest::dialled(&sidecar).await);
        }
        assert_eq!(next().await, lost(WireError::Closed));
        let _guest = Guest::greets(&sidecar).await;
        assert_eq!([next().await, next().await], up);
    }

    #[tokio::test(start_paused = true)]
    async fn a_guest_that_does_not_get_ready_is_asked_as_well() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock");
        let sidecar = UnixListener::bind(&socket).unwrap();
        let port = VsockPort { socket, port: 1 };
        let (notices, _inbox) = mpsc::channel(32);
        let (_agent, requests) = Agent::new();
        let run_of_vm = Incarnation::new(UnixMillis(1), [1; 10]);
        let clock = Clock::start();
        let door = Arc::new(door(clock, &notices));
        tokio::spawn(run(port, run_of_vm, clock, door, requests, notices));

        let mut guest = Guest::begins(&sidecar).await;
        let started = Instant::now();
        assert_eq!(guest.hears().await, ToAgent::Report);
        assert!(started.elapsed() >= REPORT_EVERY);
        guest
            .say(FromAgent::Report(Box::new(report(hello()))))
            .await;
        // What it said while it was starting may be wrong by now.
        guest.say(FromAgent::Ready).await;
        let ready = Instant::now();
        assert_eq!(guest.hears().await, ToAgent::Report);
        assert!(ready.elapsed() < ANSWER_TIME);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_the_agent_does_not_answer_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock");
        let sidecar = UnixListener::bind(&socket).unwrap();
        let port = VsockPort { socket, port: 1 };
        let kind = roost_vmm_proto::StreamKind::Connect { port: 22 };
        let started = Instant::now();
        let (_offer, client) = crate::sockets::offer();
        let (opened, _guest) = tokio::join!(
            super::super::open(&port, kind, client),
            Guest::dialled(&sidecar)
        );
        let error = opened.err().unwrap();
        assert_eq!(error.kind, roost_vmm_proto::ErrorKind::GuestUnresponsive);
        // roostd gives up after 10 s, and then it cannot tell why.
        assert!(started.elapsed() < Duration::from_secs(7));
    }

    fn report(agent: AgentHello) -> GuestReport {
        let nic = NicReport {
            name: "eth\u{1b}0".repeat(100),
            mac: Mac::new([2; 6]),
            addresses: vec!["::1".into(); 100],
        };
        GuestReport {
            agent,
            arch: Arch::X86_64,
            kernel: "k".repeat(5000),
            hostname: "web\n".into(),
            machine_id: "m".into(),
            uptime_ms: 5,
            cpus: 1,
            memory: MiB(512),
            nics: vec![nic; 100],
            disk_serials: vec!["\0".into(); 100],
            smbios_uuid: Some("u".into()),
            login: None,
            activity: None,
        }
    }

    fn hostile_bytes() -> impl Strategy<Value = Vec<u8>> {
        let error = AgentError {
            code: AgentErrorCode::Failed,
            message: "x".repeat(5000),
        };
        let messages = [
            FromAgent::Hello(hello()),
            FromAgent::Ready,
            FromAgent::Done,
            FromAgent::Report(Box::new(report(hello()))),
            FromAgent::Error(error),
        ];
        let valid = messages.map(|message| encode_message(&message).unwrap());
        let greeting = [valid[0].clone(), valid[2].clone()].concat();
        let change = (any::<prop::sample::Index>(), any::<u8>());
        let mutated = (prop::sample::select(valid.to_vec()), vec(change, 0..2));
        let mutated = mutated.prop_map(|(mut frame, changes)| {
            for (index, byte) in changes {
                let index = index.index(frame.len());
                frame[index] = byte;
            }
            frame
        });
        let part = prop_oneof![4 => mutated, 1 => vec(any::<u8>(), 0..64)];
        // Most of it is only reached after a proper greeting.
        (prop::bool::weighted(0.8), vec(part, 0..8)).prop_map(move |(greets, parts)| {
            let greeting = if greets { &greeting[..] } else { &[] };
            [greeting, &parts.concat()].concat()
        })
    }

    /// Whatever the guest sends, every request is answered, and what goes on is short.
    async fn attack(bytes: Vec<u8>) {
        let clock = Clock::start();
        let mut talk = Talk {
            frames: Frames::new(&bytes[..]),
            writer: tokio::io::sink(),
            remarks: BudgetMeter::new(REMARKS, clock.now()),
            clock,
            phase: TalkPhase::New,
            answers: false,
            report_at: Instant::now(),
        };
        let (notices, mut inbox) = mpsc::channel(32);
        let incarnation = Incarnation::new(UnixMillis(1), [1; 10]);
        let Ok(hello) = talk.greet(incarnation, &door(clock, &notices)).await else {
            return;
        };
        let shutdown = AgentCommand::Shutdown { reboot: true };
        for command in [AgentCommand::Report, shutdown].into_iter().cycle() {
            let (reply, result) = talk.ask(&hello, command, &notices).await;
            if let Err(error) = reply {
                assert!(error.message.len() <= 2 * MAX_AGENT_TEXT);
            }
            if result.is_err() {
                break;
            }
        }
        let mut greetings = 0;
        while let Ok(notice) = inbox.try_recv() {
            match notice {
                Notice::Agent(AgentEvent::Ready { .. }) => greetings += 1,
                Notice::Agent(AgentEvent::Report(report)) => check(&report),
                _ => panic!("another notice"),
            }
        }
        assert!(greetings <= 1);
    }

    fn check(report: &GuestReport) {
        assert!(report.nics.len() <= MAX_AGENT_ITEMS);
        assert!(report.disk_serials.len() <= MAX_AGENT_ITEMS);
        let mut texts = vec![&report.kernel, &report.hostname, &report.machine_id];
        texts.extend([&report.agent.version, &report.agent.boot_id]);
        texts.extend(report.disk_serials.iter().chain(&report.smbios_uuid));
        for nic in &report.nics {
            assert!(nic.addresses.len() <= MAX_AGENT_ITEMS);
            texts.push(&nic.name);
            texts.extend(&nic.addresses);
        }
        for text in texts {
            assert!(text.len() <= MAX_AGENT_TEXT);
            assert!(!text.contains(char::is_control));
        }
    }

    #[test]
    fn no_bytes_break_the_client() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut runner = TestRunner::default();
        let result = runner.run(&hostile_bytes(), |bytes| {
            runtime.block_on(attack(bytes));
            Ok(())
        });
        result.unwrap();
    }
}
