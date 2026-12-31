use std::io;

use roost_agent_proto::{AgentError, AgentErrorCode, Frame, FrameDecoder, encode_message};
use roost_vmm_proto::{AgentRefusal, BackendError, MAX_AGENT_TEXT, clean};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const PIECE: usize = 64 << 10;

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("the agent hung up")]
    Closed,
    #[error("the agent does not answer")]
    Silent,
    #[error("the agent broke the protocol: {0}")]
    Broken(String),
}

impl From<io::Error> for WireError {
    fn from(_: io::Error) -> Self {
        Self::Closed
    }
}

/// Says that these are the guest's words, so that they do not pass for roost's.
pub fn refused(error: &AgentError) -> BackendError {
    let message = clean(&error.message, MAX_AGENT_TEXT);
    let who = match error.code {
        AgentErrorCode::Unsupported => "the guest's agent is too old for this",
        _ => "the guest says",
    };
    let refusal = match error.code {
        AgentErrorCode::NotFound => AgentRefusal::NotFound,
        AgentErrorCode::PermissionDenied | AgentErrorCode::Refused => AgentRefusal::NotAllowed,
        AgentErrorCode::InUse => AgentRefusal::InUse,
        _ => AgentRefusal::Other,
    };
    BackendError::agent_refused(refusal, format!("{who}: {message}"))
}

/// Holds at most one frame and what came with its end.
pub struct Frames<R> {
    reader: R,
    decoder: FrameDecoder,
    buffer: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Frames<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            decoder: FrameDecoder::default(),
            buffer: vec![0; PIECE],
        }
    }

    /// Cancel safe.
    pub async fn next(&mut self) -> Result<Frame, WireError> {
        loop {
            let frame = self.decoder.take();
            if let Some(frame) = frame.map_err(|error| WireError::Broken(error.to_string()))? {
                return Ok(frame);
            }
            match self.reader.read(&mut self.buffer).await? {
                0 => return Err(WireError::Closed),
                count => self.decoder.push(&self.buffer[..count]),
            }
        }
    }
}

pub async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> Result<(), WireError> {
    let frame = encode_message(message).map_err(|error| WireError::Broken(error.to_string()))?;
    Ok(writer.write_all(&frame).await?)
}
