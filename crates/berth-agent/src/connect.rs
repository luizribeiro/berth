use std::{io, net::Ipv4Addr, time::Duration};

use berth_agent_proto::{AgentError, FrameKind, StreamControl, encode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        unix,
    },
    select,
    time::timeout,
};

use crate::wire::{CHUNK, Frames, invalid, io_error, send, write};

const CONNECT_TIME: Duration = Duration::from_secs(10);

pub async fn dial(port: u16) -> Result<TcpStream, AgentError> {
    let service = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let connected = match timeout(CONNECT_TIME, service).await {
        Ok(connected) => connected,
        Err(_) => Err(io::ErrorKind::TimedOut.into()),
    };
    connected.map_err(|error| io_error(&format!("port {port}"), &error))
}

/// Until the host hangs up. It does that once both sides said `StdinEof`.
pub async fn run(
    service: TcpStream,
    frames: &mut Frames,
    writer: &mut unix::OwnedWriteHalf,
) -> io::Result<()> {
    service.set_nodelay(true)?;
    let (output, input) = service.into_split();
    let to_host = async {
        to_host(output, writer).await?;
        std::future::pending().await
    };
    select! {
        ended = to_service(frames, input) => ended,
        failed = to_host => failed,
    }
}

async fn to_service(frames: &mut Frames, mut service: OwnedWriteHalf) -> io::Result<()> {
    while let Some(frame) = frames.next().await? {
        match frame.kind {
            FrameKind::Stdin => select! {
                // A service that stopped reading may still have something to say.
                _ = service.write_all(&frame.payload) => {}
                () = frames.closed() => return Ok(()),
            },
            FrameKind::Json => {
                if let Ok(StreamControl::StdinEof) = frame.message() {
                    let _ = service.shutdown().await;
                }
            }
            FrameKind::Stdout | FrameKind::Stderr => {}
        }
    }
    Ok(())
}

async fn to_host(mut service: OwnedReadHalf, writer: &mut unix::OwnedWriteHalf) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK];
    while let Ok(count @ 1..) = service.read(&mut buffer).await {
        let frame = encode(FrameKind::Stdout, &buffer[..count]).map_err(invalid)?;
        write(writer, &frame).await?;
    }
    send(writer, &StreamControl::StdinEof).await
}
