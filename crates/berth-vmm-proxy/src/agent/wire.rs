use std::io;

use berth_agent_proto::{Frame, FrameDecoder, encode_message};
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
