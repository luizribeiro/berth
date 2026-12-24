use serde::Serialize;

pub const HEADER_LEN: usize = 8;
pub const MAX_BODY: usize = 1 << 20;

/// `{ len: u32 BE, nfds: u8, kind: u8, reserved: u16 }`, then `len` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub len: u32,
    /// File descriptors that ride with the frame over `SCM_RIGHTS`.
    pub nfds: u8,
    pub kind: FrameKind,
}

/// Frames of an unknown kind are skipped by their length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Message,
    GuestRequest,
    Unknown(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("the frame body is larger than {MAX_BODY} bytes")]
    TooLarge,
    #[error("the frame body is malformed")]
    Malformed,
}

pub fn encode<T: Serialize>(
    _kind: FrameKind,
    _nfds: u8,
    _message: &T,
) -> Result<Vec<u8>, FrameError> {
    todo!()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub header: Header,
    pub body: Vec<u8>,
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
    pub fn take(&mut self) -> Result<Option<Decoded>, FrameError> {
        todo!()
    }
}
