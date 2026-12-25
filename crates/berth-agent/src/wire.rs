use std::io;

use berth_agent_proto::{
    AgentError, AgentErrorCode, Frame, FrameDecoder, FrameError, encode_message,
};
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
};

/// Payload of one data frame. The host passes them on in frames of at most this size.
pub const CHUNK: usize = 64 << 10;

/// Linux spreads a larger write over several descriptors, and the host's vsock device drops such a
/// packet.
pub const MAX_WRITE: usize = 16 << 10;

pub struct Frames {
    reader: OwnedReadHalf,
    decoder: FrameDecoder,
    buffer: Box<[u8]>,
}

impl Frames {
    pub fn new(reader: OwnedReadHalf) -> Self {
        Self {
            reader,
            decoder: FrameDecoder::default(),
            buffer: vec![0; CHUNK].into(),
        }
    }

    /// `None` once the host hung up. Nothing is lost when the future is dropped.
    pub async fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            if let Some(frame) = self.decoder.take().map_err(invalid)? {
                return Ok(Some(frame));
            }
            match self.reader.read(&mut self.buffer).await? {
                0 => return Ok(None),
                count => self.decoder.push(&self.buffer[..count]),
            }
        }
    }
}

pub fn invalid(error: FrameError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub async fn send(writer: &mut OwnedWriteHalf, message: &impl Serialize) -> io::Result<()> {
    write(writer, &encode_message(message).map_err(invalid)?).await
}

pub async fn write(writer: &mut OwnedWriteHalf, bytes: &[u8]) -> io::Result<()> {
    for part in bytes.chunks(MAX_WRITE) {
        writer.write_all(part).await?;
    }
    Ok(())
}

pub fn agent_error(code: AgentErrorCode, message: impl Into<String>) -> AgentError {
    AgentError {
        code,
        message: message.into(),
    }
}

/// `what` says what was tried, as in "cannot run sh".
pub fn io_error(what: &str, error: &io::Error) -> AgentError {
    let code = match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => AgentErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => AgentErrorCode::PermissionDenied,
        io::ErrorKind::InvalidInput => AgentErrorCode::Invalid,
        io::ErrorKind::ConnectionRefused => AgentErrorCode::ConnectionRefused,
        _ => AgentErrorCode::Failed,
    };
    agent_error(code, format!("{what}: {error}"))
}
