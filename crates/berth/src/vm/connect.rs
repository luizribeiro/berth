use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context as _, anyhow, bail};
use berth_api::{AgentState, ConnectQuery, ProblemCode, StreamChannel, Vm, VmPath, ops};
use berth_client::{ApiStream, Client, ClientError};
use berth_spec::VmPhase;
use berth_types::{Millis, Name, Protocol, StreamControl};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

use super::{
    Which, get,
    starting::{Patience, Wait, has_code, is_starting},
};
use crate::{app::App, output, parse};

const BUFFER: usize = 32 << 10;
/// How long a guest may take to start before a missing agent is no surprise any more.
pub const BOOT: Millis = Millis(5 * 60_000);
/// For a server that speaks first. One that is there does so at once.
const GREETING: Duration = Duration::from_secs(10);

#[derive(Debug, clap::Args)]
pub struct Connect {
    #[command(flatten)]
    which: Which,
    /// The port in the guest.
    #[arg(value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    /// Connect standard input and output, as a proxy command for ssh does.
    #[arg(long, conflicts_with = "listen")]
    stdio: bool,
    /// Listen on this address of this device, and connect whoever connects to it. A free port of
    /// 127.0.0.1 is taken when you give none.
    #[arg(long, value_name = "ADDRESS:PORT")]
    listen: Option<SocketAddr>,
    /// The server in the guest speaks first, and is not there yet if nobody does.
    #[arg(long, hide = true, requires = "stdio")]
    greeted: bool,
    #[command(flatten)]
    wait: Wait,
}

pub async fn connect(app: &App, options: Connect) -> anyhow::Result<()> {
    let which = &options.which;
    let client = app.client().await?;
    let guest = Guest {
        client,
        path: which.path(),
        project: which.project.clone(),
        port: options.port,
        wait: options.wait.limit(app),
    };
    if options.stdio {
        let mut patience = Patience::new(guest.wait);
        let (stream, greeting) = if options.greeted {
            guest.open_to_server(&mut patience).await?
        } else {
            (guest.open_once_started(&mut patience).await?, Vec::new())
        };
        let (stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
        let greeted = async {
            stdout.write_all(&greeting).await?;
            stdout.flush().await
        };
        output::written(greeted.await)?;
        // Whoever reads the output learns that there is no more only when this process ends.
        return relay(stream, stdin, stdout, Until::GuestIsDone).await;
    }
    match which.get(&guest.client).await {
        Ok(vm) => check(&vm, options.port)?,
        // Whoever may only connect finds out by connecting.
        Err(error) if error.is_denied() => {}
        Err(error) => return Err(error.into()),
    }
    let free = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let address = options.listen.unwrap_or(free);
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("listening on {address}"))?;
    let address = listener.local_addr()?;
    if app.is_json() {
        let port = options.port;
        output::json_line(&json!({ "listen": address, "vm": which.vm, "port": port }))?;
    } else {
        output::line(format!("{address} -> {} port {}", which.vm, options.port))?;
    }
    loop {
        let (connection, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // The connections that are open go on, and the next one may work.
            Err(error) => {
                output::warn(format!("a connection to {address} failed: {error}"));
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let guest = guest.clone();
        tokio::spawn(async move {
            if let Err(error) = guest.serve(connection).await {
                output::warn(format!("{peer}: {error:#}"));
            }
        });
    }
}

/// Whether a connection has a chance. A trial would tell more, and could use up a service that
/// takes one client only.
fn check(vm: &Vm, port: u16) -> anyhow::Result<()> {
    let (name, status) = (&vm.metadata.name, &vm.status);
    let phase = status.phase;
    match phase {
        VmPhase::Running | VmPhase::Starting | VmPhase::Unknown => {}
        _ => bail!("{name} is {phase}, so nothing in it can be reached"),
    }
    let mut forwards = status.forwards.iter();
    let is_forwarded =
        forwards.any(|forward| forward.protocol == Protocol::Tcp && forward.guest_port == port);
    let is_young = (status.incarnation).is_none_or(|run| parse::now() < run.time().after(BOOT));
    match status.agent.state {
        _ if is_forwarded => {}
        AgentState::Lost => output::note(format!(
            "berth: the guest agent in {name} does not answer now; connections work once it does"
        )),
        AgentState::Starting => output::note(format!(
            "berth: the guest agent in {name} is still starting; connections work once it answers"
        )),
        AgentState::Absent if is_young => output::note(format!(
            "berth: no guest agent has answered in {name} yet; connections work once one does"
        )),
        AgentState::Absent => bail!(
            "no guest agent has answered in {name}, and the VM does not forward its port {port}, \
             so nothing can connect to it"
        ),
        _ => {}
    }
    Ok(())
}

#[derive(Clone)]
struct Guest {
    client: Client,
    path: VmPath,
    project: Option<Name>,
    port: u16,
    wait: Option<Duration>,
}

impl Guest {
    async fn open(&self) -> Result<ApiStream, ClientError> {
        let query = ConnectQuery {
            project: self.project.clone(),
            port: self.port,
        };
        self.client
            .stream(&ops::VM_CONNECT, self.path.clone(), query)
            .await
    }

    async fn open_once_started(&self, patience: &mut Patience) -> Result<ApiStream, ClientError> {
        loop {
            match self.open().await {
                Ok(stream) => return Ok(stream),
                Err(error) => patience.forgives(error).await?,
            }
        }
    }

    /// Tries again until the server in the guest has said something, which is returned too. A port of
    /// the host that leads to the guest accepts a connection also if nobody in the guest does.
    async fn open_to_server(
        &self,
        patience: &mut Patience,
    ) -> anyhow::Result<(ApiStream, Vec<u8>)> {
        let port = self.port;
        let mut is_ready = false;
        loop {
            let error = match self.open().await {
                Ok(mut stream) => match timeout(patience.at_most(GREETING), stream.recv()).await {
                    Ok(Ok(Some((StreamChannel::Stdout, data)))) => {
                        return Ok((stream, data.to_vec()));
                    }
                    _ => anyhow!("nobody in the guest answers on port {port}"),
                },
                Err(error) if is_starting(&error) => error.into(),
                // What a guest starts when it boots is there once it is ready, so a guest that was
                // ready before it refused has no such server.
                Err(error) if has_code(&error, ProblemCode::GuestRefused) && !is_ready => {
                    let vm = get(&self.client, self.path.clone(), self.project.clone()).await?;
                    is_ready = vm.status.agent.state == AgentState::Ready;
                    error.into()
                }
                Err(error) => return Err(error.into()),
            };
            let what = format!("port {port} of the guest, which is still starting");
            if !patience.lasts(&what).await {
                return Err(error);
            }
        }
    }

    async fn serve(&self, connection: TcpStream) -> anyhow::Result<()> {
        let mut patience = Patience::new(self.wait);
        let stream = self.open_once_started(&mut patience).await?;
        let (reader, writer) = connection.into_split();
        relay(stream, reader, writer, Until::BothAreDone).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    GuestIsDone,
    /// Each side can end its own direction and still receive, as in TCP.
    BothAreDone,
}

async fn relay(
    stream: ApiStream,
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    until: Until,
) -> anyhow::Result<()> {
    let (mut sender, mut receiver) = stream.split();
    let done = serde_json::to_vec(&StreamControl::StdinEof)?;
    let to_guest = async {
        let mut buffer = vec![0; BUFFER];
        loop {
            // A connection that broke has nothing more to say either.
            let read = reader.read(&mut buffer).await.unwrap_or(0);
            let (channel, data) = match read {
                0 => (StreamChannel::Control, done.clone()),
                read => (StreamChannel::Stdin, buffer[..read].to_vec()),
            };
            // The receiver finds out why it failed, after the last data.
            if sender.send(channel, data.into()).await.is_err() || read == 0 {
                return;
            }
        }
    };
    // Whether the guest hung up, or only has nothing more to say.
    let from_guest = async {
        loop {
            match receiver.recv().await.map_err(ClientError::from)? {
                None => return Ok(true),
                Some((StreamChannel::Stdout, data)) => {
                    let written = async {
                        writer.write_all(&data).await?;
                        writer.flush().await
                    };
                    match until {
                        Until::GuestIsDone => output::written(written.await)?,
                        Until::BothAreDone => {
                            written.await.context("passing on what the VM sent")?
                        }
                    }
                }
                Some((StreamChannel::Control, data))
                    if matches!(serde_json::from_slice(&data), Ok(StreamControl::StdinEof)) =>
                {
                    // It fails only when nobody reads any more.
                    let _ = writer.shutdown().await;
                    return anyhow::Ok(false);
                }
                Some(_) => {}
            }
        }
    };
    tokio::pin!(to_guest, from_guest);
    tokio::select! {
        biased;
        closed = &mut from_guest => {
            if !closed? && until == Until::BothAreDone {
                to_guest.await;
            }
        }
        () = &mut to_guest => {
            from_guest.await?;
        }
    }
    Ok(())
}
