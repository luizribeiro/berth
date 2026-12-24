pub const MAX_FRAME: usize = 1 << 20;

/// `u32` big-endian length of what follows, `u8` kind, payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Json = 0,
    Stdin = 1,
    Stdout = 2,
    Stderr = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("the frame is larger than {MAX_FRAME} bytes")]
    TooLarge,
    #[error("unknown frame kind {0}")]
    UnknownKind(u8),
    #[error("the frame is malformed")]
    Malformed,
}

pub fn encode(_kind: FrameKind, _payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    todo!()
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// `None` when more bytes are needed. After an error the connection must be closed.
    pub fn take(&mut self) -> Result<Option<Frame>, FrameError> {
        todo!()
    }
}
