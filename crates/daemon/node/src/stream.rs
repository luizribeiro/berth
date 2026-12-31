use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Weak},
    time::Duration,
};

use roost_api::{
    AgentState, LockInfo, OpKind, Problem, ProblemCode, StreamChannel, VmLog, VmProcesses,
};
use roost_caps::Cap;
use roost_ops::vmm_problem;
use roost_privd_proto::{ActiveState, CoreRequest, HostReply, UnitState};
use roost_service::{InUse, StreamFrame, StreamRequest, VmStream};
use roost_spec::FieldError;
use roost_types::{Millis, Protocol, StreamControl, VmId, VmUse};
use roost_vmm_proto::{
    Ack, AgentCommand, ErrorKind, ExecDecoder, MAX_EXEC_PAYLOAD, StreamKind, VmmCommand,
    encode_exec,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
    sync::mpsc,
    time::timeout,
};

use crate::{
    Node,
    operations::locked,
    platform::{ask, unexpected},
    records::VmRow,
};

const CHUNK: usize = 32 << 10;
/// Frames that wait for a slow reader, in each direction. Then the guest has to wait.
const QUEUE: usize = 16;
/// For a port of this host.
const DIAL: Duration = Duration::from_secs(2);
const LAST_WORDS: Duration = Duration::from_secs(5);

/// How a stream counts as use of its VM.
enum Counts {
    WhileOpen(#[expect(dead_code, reason = "counts until it is dropped")] InUse),
    /// A console can stay open for days without anybody at it.
    WhenTyped(Weak<Node>),
}

impl Counts {
    fn typed(&self, vm: VmId) {
        if let Self::WhenTyped(node) = self
            && let Some(node) = node.upgrade()
        {
            node.saw_use(vm, VmUse::Console);
        }
    }
}

impl Node {
    /// The host has the output, so this neither needs a VM that runs nor disturbs one.
    pub async fn log(&self, vm: VmId, previous: bool) -> Result<VmLog, Problem> {
        let request = CoreRequest::ConsoleLog {
            vm,
            before: previous,
        };
        match ask(&self.deps, request).await? {
            HostReply::Console(Some(log)) => Ok(VmLog {
                incarnation: log.incarnation,
                text: String::from_utf8_lossy(&log.output).into_owned(),
            }),
            HostReply::Console(None) => {
                (self
                    .platform
                    .offer_for(&self.row(vm).await?.record.definition)?
                    .has(Cap::SerialConsole))
                .map_err(|why| Problem::unsupported(vec![FieldError::unsupported("", why)]))?;
                let detail = if previous {
                    "there is no output of an earlier run since the node booted"
                } else {
                    "the VM has shown nothing on its console since the node booted"
                };
                Err(Problem::new(ProblemCode::Conflict, detail))
            }
            _ => Err(unexpected()),
        }
    }

    pub async fn processes(
        &self,
        vm: VmId,
        incarnation: roost_types::Incarnation,
    ) -> Result<VmProcesses, Problem> {
        let client = self.process_client(vm, incarnation)?;
        let ask = VmmCommand::Agent(AgentCommand::Processes);
        let answer = client
            .command(ask, Millis(3000))
            .await
            .map_err(vmm_problem)?;
        let Ack::Processes(snapshot) = answer else {
            return Err(Problem::new(
                ProblemCode::Unavailable,
                "no process snapshot from the guest agent",
            ));
        };
        if client.hello().incarnation != incarnation {
            return Err(Problem::new(ProblemCode::Conflict, "the VM has restarted"));
        }
        Ok(VmProcesses {
            boot_id: snapshot.boot_id,
            incarnation,
            uptime_ms: snapshot.uptime_ms,
            truncated: snapshot.truncated,
            processes: snapshot.processes,
        })
    }

    pub async fn open(
        self: &Arc<Self>,
        vm: VmId,
        request: StreamRequest,
    ) -> Result<VmStream, Problem> {
        // Before this looks at the VM. Otherwise the VM could be taken for idle in between.
        let counts = match request {
            StreamRequest::Console { .. } => Counts::WhenTyped(Arc::downgrade(self)),
            _ => Counts::WhileOpen(self.opened(vm, VmUse::Stream)),
        };
        let unit = self.unit(vm).await?;
        let row = self.row(vm).await?.record;
        let is_console = matches!(request, StreamRequest::Console { .. });
        let idles = (row.lock.as_ref()).filter(|lock| lock.reason == crate::usage::IDLE);
        // A console shows why a guest does not go down, and to look at it is no use of the VM.
        if let Some(lock) = idles.filter(|_| !is_console) {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let Some(unit) = unit else {
            let problem = Problem::new(ProblemCode::Conflict, "the VM is not running");
            return Err(match request {
                StreamRequest::Console { .. } => problem.with_hint(format!(
                    "`roost vm log {}` shows what its console has shown last",
                    row.name
                )),
                // A guest asks again until its new VM is up. The guest API takes that for work, and a
                // conflict for a refusal.
                _ => (row.lock.as_ref().filter(|lock| brings_up(lock)))
                    .map_or(problem, |lock| locked(lock, self.deps.clock.now())),
            });
        };
        if !is_console && let Some(why) = self.pause_for_stream(&unit) {
            return Err(Problem::new(ProblemCode::Conflict, why));
        }
        let port = match request {
            StreamRequest::Connect { port } => Some(port),
            _ => None,
        };
        // passt accepts whether or not somebody in the guest does, so the agent comes first.
        if self.link_status(vm, Some(&unit)).0.state != AgentState::Ready
            && let Some((forward, stream)) = through_forward(&row, &unit, port).await
        {
            return Ok(carry(vm, stream, false, Some(forward), counts));
        }
        let is_framed = matches!(request, StreamRequest::Exec(_));
        let wanted = match &request {
            StreamRequest::Connect { port } => format!("connect to its port {port}"),
            _ => "run commands in it".to_owned(),
        };
        let kind = match request {
            StreamRequest::Console { replay_bytes } => StreamKind::Serial {
                port: 0,
                replay: replay_bytes,
            },
            StreamRequest::Exec(request) => StreamKind::Exec(request),
            StreamRequest::Connect { port } => StreamKind::Connect { port },
        };
        self.check_command(&unit, &row.definition, kind.needs())?;
        let client = self.client(vm).await;
        let client = client.map_err(|error| self.no_proxy(&row, &unit, error))?;
        let stream = match client.open_stream(kind).await {
            Ok(stream) => stream,
            Err(error) if error.kind == ErrorKind::GuestUnresponsive => {
                return match through_forward(&row, &unit, port).await {
                    Some((forward, stream)) => Ok(carry(vm, stream, false, Some(forward), counts)),
                    None => Err(self.no_agent(&row, &wanted, &error)),
                };
            }
            Err(error) => return Err(vmm_problem(error)),
        };
        Ok(carry(vm, stream, is_framed, None, counts))
    }
}

/// Whether the VM runs once the operation that holds it is over.
fn brings_up(lock: &LockInfo) -> bool {
    let kinds = [OpKind::Create, OpKind::Start, OpKind::Restart].map(OpKind::key);
    kinds.contains(&lock.reason.as_str())
}

/// Connects to a port of the guest as anybody on this host can, if the VM forwards it.
async fn through_forward(
    row: &VmRow,
    unit: &UnitState,
    port: Option<u16>,
) -> Option<(SocketAddrV4, TcpStream)> {
    // Anything may listen on the port of a VM whose network is down.
    if unit.net != ActiveState::Active {
        return None;
    }
    let forwards = row.spec().forwards().zip(&row.definition.forwards);
    for ((nic, name, forward), host) in forwards {
        let fits = forward.protocol == Protocol::Tcp && Some(forward.guest_port) == port;
        // What waits for a restart of the VM is no way into the one that runs.
        let runs = (row.running.as_ref()).is_none_or(|running| {
            (running.spec.forwards()).any(|known| known == (nic, name, forward))
        });
        if !fits || !runs {
            continue;
        }
        let address = match *host.ip() {
            Ipv4Addr::UNSPECIFIED => Ipv4Addr::LOCALHOST,
            address => address,
        };
        let address = SocketAddrV4::new(address, host.port());
        if let Ok(Ok(stream)) = timeout(DIAL, TcpStream::connect(address)).await {
            return Some((*host, stream));
        }
    }
    None
}

fn carry(
    vm: VmId,
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    is_framed: bool,
    forward: Option<SocketAddrV4>,
    counts: Counts,
) -> VmStream {
    let (guest_out, guest_in) = tokio::io::split(stream);
    let (input, from_caller) = mpsc::channel(QUEUE);
    let (to_caller, output) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        // Each half ends the other one, because a caller closes the stream by dropping either.
        let done = tokio::select! {
            done = send(from_caller, &to_caller, guest_in, is_framed, || counts.typed(vm)) => done,
            done = receive(guest_out, &to_caller, is_framed) => done,
            () = abandoned(&to_caller) => Ok(()),
        };
        if let Err(error) = done {
            tracing::debug!(%vm, %error, "a stream into a guest broke");
        }
    });
    VmStream {
        input,
        output,
        forward,
    }
}

/// The caller is gone, and the guest had time to take what the caller said last.
async fn abandoned(caller: &mpsc::Sender<StreamFrame>) {
    caller.closed().await;
    tokio::time::sleep(LAST_WORDS).await;
}

async fn send(
    mut frames: mpsc::Receiver<StreamFrame>,
    caller: &mpsc::Sender<StreamFrame>,
    mut guest: WriteHalf<impl AsyncWrite>,
    is_framed: bool,
    typed: impl Fn(),
) -> anyhow::Result<()> {
    loop {
        let frame = tokio::select! {
            biased;
            frame = frames.recv() => frame,
            () = caller.closed() => None,
        };
        let Some(frame) = frame else { return Ok(()) };
        if is_framed {
            // An empty frame is one as well.
            let mut rest = &frame.data[..];
            loop {
                let (chunk, more) = rest.split_at(rest.len().min(MAX_EXEC_PAYLOAD));
                let bytes = encode_exec(frame.channel as u8, chunk)?;
                guest.write_all(&bytes).await?;
                rest = more;
                if rest.is_empty() {
                    break;
                }
            }
        } else if frame.channel == StreamChannel::Stdin {
            typed();
            guest.write_all(&frame.data).await?;
        } else if matches!(
            serde_json::from_slice(&frame.data),
            Ok(StreamControl::StdinEof)
        ) {
            // The guest may still have something to say.
            guest.shutdown().await?;
        }
    }
}

async fn receive(
    mut guest: ReadHalf<impl AsyncRead>,
    frames: &mpsc::Sender<StreamFrame>,
    is_framed: bool,
) -> anyhow::Result<()> {
    let mut decoder = ExecDecoder::default();
    let mut buffer = vec![0; CHUNK];
    loop {
        let count = guest.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        if !is_framed {
            let data = buffer[..count].to_vec().into();
            let channel = StreamChannel::Stdout;
            frames.send(StreamFrame { channel, data }).await?;
            continue;
        }
        decoder.push(&buffer[..count]);
        while let Some(frame) = decoder.take()? {
            // The decoder lets no other channel through.
            let Some(channel) = StreamChannel::from_byte(frame.channel) else {
                continue;
            };
            let data = frame.payload.into();
            frames.send(StreamFrame { channel, data }).await?;
        }
    }
}
