use serde::{Serialize, de::DeserializeOwned};

pub const MAX_FRAME: usize = 2 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("the frame is larger than {MAX_FRAME} bytes")]
    TooLarge,
    #[error("the frame is malformed")]
    Malformed,
}

/// `u32` big-endian length, then postcard.
pub fn encode<T: Serialize>(_message: &T) -> Result<Vec<u8>, FrameError> {
    todo!()
}

/// Collects bytes from a stream and yields whole messages.
#[derive(Debug, Default)]
pub struct FrameBuffer {
    pending: Vec<u8>,
}

impl FrameBuffer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// `None` when more bytes are needed. After an error the connection must be closed.
    pub fn take<T: DeserializeOwned>(&mut self) -> Result<Option<T>, FrameError> {
        todo!()
    }
}
