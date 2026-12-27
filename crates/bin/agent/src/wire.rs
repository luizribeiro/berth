use std::{io, time::Duration};

use berth_agent_proto::{
    AgentError, AgentErrorCode, Frame, FrameDecoder, FrameError, encode_message,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    time::sleep,
};

/// Payload of one data frame. The host passes them on in frames of at most this size.
pub const CHUNK: usize = 64 << 10;

/// Linux spreads a larger write over several descriptors, and the host's vsock device drops such a
/// packet.
pub const MAX_WRITE: usize = 16 << 10;

const CLOSED_INTERVAL: Duration = Duration::from_secs(1);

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

    /// Returns when the host hangs up, whatever it says until then.
    pub async fn wait_for_close(&mut self) {
        while let Ok(1..) = self.reader.read(&mut self.buffer).await {}
    }

    /// Returns when the host has hung up, also while there is something left to read. For whoever
    /// waits for a reader that may never come.
    pub async fn closed(&self) {
        let closed = PollFlags::RDHUP | PollFlags::HUP;
        loop {
            // Tokio cannot wait for this alone: a socket with unread data is always ready.
            sleep(CLOSED_INTERVAL).await;
            let mut socket = [PollFd::new(self.reader.as_ref(), closed)];
            let now = Timespec::default();
            if poll(&mut socket, Some(&now)).is_ok() && socket[0].revents().intersects(closed) {
                return;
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
