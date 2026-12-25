use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::Context as _;
use berth_api::{ConnectQuery, StreamChannel, VmPath, ops};
use berth_client::{ApiStream, Client, ClientError};
use berth_types::{Name, StreamControl};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::sleep,
};

use super::Which;
use crate::{app::App, output};

const BUFFER: usize = 32 << 10;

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
}

pub async fn connect(app: &App, options: Connect) -> anyhow::Result<()> {
    let which = &options.which;
    let client = app.client().await?;
    let guest = Guest {
        client,
        path: which.path(),
        project: which.project.clone(),
        port: options.port,
    };
    if options.stdio {
        let stream = guest.open().await?;
        let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
        // Whoever reads the output learns that there is no more only when this process ends.
        return relay(stream, stdin, stdout, Until::GuestIsDone).await;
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

#[derive(Clone)]
struct Guest {
    client: Client,
    path: VmPath,
    project: Option<Name>,
    port: u16,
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

    async fn serve(&self, connection: TcpStream) -> anyhow::Result<()> {
        let stream = self.open().await?;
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
