use std::{io, sync::Arc};

use roost_vmm_proto::{
    Decoded, FrameDecoder, FrameError, HEADER_LEN, Header, Message, ToBackend, encode,
};
use rustix::net::{SendFlags, send};
use tokio::{
    io::{AsyncReadExt, Interest},
    net::UnixStream,
};

use super::fds::{Closer, Socket};

const READ_SIZE: usize = 16 << 10;

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the connection was closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
}

/// The first message of a client, and nothing of what follows it, which may be no message at all.
/// `None` for one that only a newer release knows. Only for the side of the proxy, because roostd may
/// never read from a socket like this.
pub async fn read_first(client: &mut UnixStream) -> Result<Option<ToBackend>, LinkError> {
    let mut header = [0; HEADER_LEN];
    client.read_exact(&mut header).await?;
    let header = Header::parse(header)?;
    let mut body = vec![0; header.len as usize];
    client.read_exact(&mut body).await?;
    Ok(Decoded { header, body }.message()?)
}

/// Both directions of a control socket. The two ends of the protocol share it.
pub fn split(socket: UnixStream) -> (FrameReader, FrameWriter) {
    split_with(socket, Closer::default())
}

pub(super) fn split_with(socket: UnixStream, closer: Closer) -> (FrameReader, FrameWriter) {
    let socket = Arc::new(Socket::new(socket, closer));
    let reader = FrameReader {
        socket: Arc::clone(&socket),
        decoder: FrameDecoder::default(),
    };
    (reader, FrameWriter { socket })
}

/// Holds at most one frame, whatever the peer sends.
pub struct FrameReader {
    socket: Arc<Socket>,
    decoder: FrameDecoder,
}

impl FrameReader {
    /// Cancel safe. After an error the connection must be closed.
    pub async fn read(&mut self) -> Result<Decoded, LinkError> {
        loop {
            if let Some(decoded) = self.decoder.take()? {
                return Ok(decoded);
            }
            self.fill().await?;
        }
    }

    async fn fill(&mut self) -> Result<(), LinkError> {
        let mut buffer = [0; READ_SIZE];
        let socket = &self.socket;
        socket.closer().ready().await;
        let count = socket
            .stream()?
            .async_io(Interest::READABLE, || socket.receive(&mut buffer))
            .await?;
        if count == 0 {
            return Err(LinkError::Closed);
        }
        self.decoder.push(&buffer[..count]);
        Ok(())
    }
}

pub struct FrameWriter {
    socket: Arc<Socket>,
}

impl FrameWriter {
    /// Not cancel safe: a frame that was cut off breaks the connection.
    pub async fn write(&mut self, message: &impl Message) -> Result<(), LinkError> {
        self.write_frame(&encode(message)?).await
    }

    /// For frames that were encoded before.
    pub async fn write_frame(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        let mut rest = frame;
        while !rest.is_empty() {
            let stream = self.socket.stream()?;
            let flags = SendFlags::DONTWAIT;
            #[cfg(not(target_os = "macos"))]
            let flags = flags | SendFlags::NOSIGNAL;
            let sent = stream
                .async_io(Interest::WRITABLE, || Ok(send(stream, rest, flags)?))
                .await?;
            rest = &rest[sent..];
        }
        Ok(())
    }
}
