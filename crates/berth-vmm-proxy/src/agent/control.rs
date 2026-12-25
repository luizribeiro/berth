use std::time::Duration;

use berth_agent_proto::{AgentHello, FrameKind, FromAgent, PROTO, ToAgent};
use berth_translate::AgentCall;
use berth_types::Incarnation;
use berth_vmm_proto::{
    Ack, AgentCommand, AgentEvent, BackendError, BudgetMeter, GuestBudget, Hint, MAX_AGENT_TEXT,
    MAX_PENDING, clean,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{sleep, timeout},
};

use super::wire::{Frames, WireError, send};
use crate::{
    clock::Clock,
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
/// It listens from before the VMM starts, so it is gone when it does not answer this often.
const SIDECAR_TRIES: u32 = 4;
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

/// Keeps a connection to the agent for as long as the VM runs, whether berthd is there or not.
pub async fn run(
    port: VsockPort,
    incarnation: Incarnation,
    clock: Clock,
    mut requests: mpsc::Receiver<Request>,
    notices: mpsc::Sender<Notice>,
) {
    let mut retry = FIRST_RETRY;
    let mut failures = 0;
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
                    ready: false,
                };
                let end = talk.run(incarnation, &mut requests, &notices).await;
                tracing::debug!(error = %end, "lost the guest's agent");
                if talk.ready {
                    retry = FIRST_RETRY;
                    let lost = AgentEvent::lost(&end.to_string());
                    let _ = notices.send(Notice::Agent(lost)).await;
                }
                retry = retry.max(PENALTY);
            }
            Err(DialError::NoGuest) => failures = 0,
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
    /// Whether the agent said that the guest is up.
    ready: bool,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Talk<R, W> {
    async fn run(
        &mut self,
        incarnation: Incarnation,
        requests: &mut mpsc::Receiver<Request>,
        notices: &mpsc::Sender<Notice>,
    ) -> WireError {
        let hello = match timeout(ANSWER_TIME, self.greet(incarnation)).await {
            Ok(Ok(hello)) => hello,
            Ok(Err(error)) => return error,
            Err(_) => return silent(),
        };
        loop {
            let result = tokio::select! {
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

    async fn greet(&mut self, incarnation: Incarnation) -> Result<AgentHello, WireError> {
        let FromAgent::Hello(hello) = self.next().await? else {
            return Err(WireError::Broken(
                "the first message must be a hello".into(),
            ));
        };
        let proto = PROTO;
        send(&mut self.writer, &ToAgent::Hello { proto, incarnation }).await?;
        match self.next().await? {
            FromAgent::Done => Ok(hello),
            FromAgent::Error(error) => {
                Err(WireError::Broken(clean(&error.message, MAX_AGENT_TEXT)))
            }
            _ => Err(WireError::Broken("the hello was not answered".into())),
        }
    }

    async fn announce(&mut self, hello: &AgentHello, notices: &mpsc::Sender<Notice>) {
        if !std::mem::replace(&mut self.ready, true) {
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
            AgentCommand::Report => ToAgent::Report,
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
        let error = match answer.unwrap_or_else(|_| Err(silent())) {
            Ok(FromAgent::Done) if question != ToAgent::Report => return (Ok(Ack::Done), Ok(())),
            Ok(FromAgent::Report(report)) if question == ToAgent::Report => {
                let report = AgentEvent::report(*report);
                let _ = notices.send(Notice::Agent(report)).await;
                return (Ok(Ack::Done), Ok(()));
            }
            Ok(FromAgent::Error(error)) => {
                let message = clean(&error.message, MAX_AGENT_TEXT);
                return (Err(BackendError::refused(message)), Ok(()));
            }
            Ok(_) => WireError::Broken("the wrong kind of answer".into()),
            Err(error) => error,
        };
        let reply = BackendError::guest_unresponsive(error.to_string());
        (Err(reply), Err(error))
    }
}

fn silent() -> WireError {
    WireError::Broken("it does not answer".into())
}

#[cfg(test)]
mod tests {
    use berth_agent_proto::{AgentError, AgentErrorCode, encode_message};
    use berth_types::{Arch, GuestReport, Mac, MiB, NicReport, UnixMillis};
    use berth_vmm_proto::MAX_AGENT_ITEMS;
    use proptest::{collection::vec, prelude::*, test_runner::TestRunner};

    use super::*;

    fn hostile_bytes() -> impl Strategy<Value = Vec<u8>> {
        let hello = AgentHello {
            proto: 1,
            version: "1".into(),
            boot_id: "b".into(),
        };
        let error = AgentError {
            code: AgentErrorCode::Failed,
            message: "x".repeat(5000),
        };
        let nic = NicReport {
            name: "eth\u{1b}0".repeat(100),
            mac: Mac::new([2; 6]),
            addresses: vec!["::1".into(); 100],
        };
        let report = GuestReport {
            agent: hello.clone(),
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
        };
        let messages = [
            FromAgent::Hello(hello),
            FromAgent::Ready,
            FromAgent::Done,
            FromAgent::Report(Box::new(report)),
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
            ready: false,
        };
        let (notices, mut inbox) = mpsc::channel(32);
        let incarnation = Incarnation::new(UnixMillis(1), [1; 10]);
        let Ok(hello) = talk.greet(incarnation).await else {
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
