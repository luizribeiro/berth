use serde::{Serialize, de::DeserializeOwned};

pub const HEADER_LEN: usize = 8;
pub const MAX_BODY: usize = 1 << 20;
/// Descriptors per frame. A receiver never needs room for more.
pub const MAX_FDS: u8 = 4;

/// `{ len: u32 BE, nfds: u8, kind: u8, reserved: u16 }`, then `len` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub len: u32,
    /// File descriptors that ride with the frame over `SCM_RIGHTS`.
    pub nfds: u8,
    pub kind: FrameKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Message,
    GuestRequest,
    /// From a newer release. Skip the body, and close the frame's descriptors.
    Unknown(u8),
}

impl FrameKind {
    const fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Message,
            1 => Self::GuestRequest,
            other => Self::Unknown(other),
        }
    }

    const fn to_byte(self) -> u8 {
        match self {
            Self::Message => 0,
            Self::GuestRequest => 1,
            Self::Unknown(byte) => byte,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("the frame body is larger than {MAX_BODY} bytes")]
    TooLarge,
    #[error("the frame has more than {MAX_FDS} descriptors")]
    TooManyFds,
    #[error("the frame body is malformed")]
    Malformed,
}

impl Header {
    fn parse([a, b, c, d, nfds, kind, _, _]: [u8; HEADER_LEN]) -> Result<Self, FrameError> {
        let len = u32::from_be_bytes([a, b, c, d]);
        if len as usize > MAX_BODY {
            return Err(FrameError::TooLarge);
        }
        if nfds > MAX_FDS {
            return Err(FrameError::TooManyFds);
        }
        Ok(Self {
            len,
            nfds,
            kind: FrameKind::from_byte(kind),
        })
    }

    fn to_bytes(self) -> [u8; HEADER_LEN] {
        let [a, b, c, d] = self.len.to_be_bytes();
        [a, b, c, d, self.nfds, self.kind.to_byte(), 0, 0]
    }
}

/// A message of the control socket.
pub trait Message: Serialize + DeserializeOwned {
    /// The kind of its frame and the number of descriptors in it. `None` for a message that only a
    /// newer release knows.
    fn frame(&self) -> Option<(FrameKind, u8)>;
}

pub fn encode(message: &impl Message) -> Result<Vec<u8>, FrameError> {
    let (kind, nfds) = message.frame().ok_or(FrameError::Malformed)?;
    let mut frame = vec![0; HEADER_LEN];
    serde_json::to_writer(&mut frame, message).map_err(|_| FrameError::Malformed)?;
    let len = frame.len() - HEADER_LEN;
    if len > MAX_BODY {
        return Err(FrameError::TooLarge);
    }
    let len = u32::try_from(len).map_err(|_| FrameError::TooLarge)?;
    frame[..HEADER_LEN].copy_from_slice(&Header { len, nfds, kind }.to_bytes());
    Ok(frame)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub header: Header,
    pub body: Vec<u8>,
}

impl Decoded {
    /// `None` for a frame of an unknown kind.
    pub fn message<M: Message>(&self) -> Result<Option<M>, FrameError> {
        if matches!(self.header.kind, FrameKind::Unknown(_)) {
            return Ok(None);
        }
        let message: M = serde_json::from_slice(&self.body).map_err(|_| FrameError::Malformed)?;
        match message.frame() {
            Some(expected) if expected != (self.header.kind, self.header.nfds) => {
                Err(FrameError::Malformed)
            }
            _ => Ok(Some(message)),
        }
    }
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    /// Take every complete frame before pushing more, or `pending` grows without a limit.
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// Whether no part of a frame is waiting for the rest of it.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// `None` when more bytes are needed. After an error the connection must be closed.
    pub fn take(&mut self) -> Result<Option<Decoded>, FrameError> {
        let Some((header, rest)) = self.pending.split_first_chunk() else {
            return Ok(None);
        };
        let header = Header::parse(*header)?;
        let len = header.len as usize;
        let Some(body) = rest.get(..len) else {
            return Ok(None);
        };
        let body = body.to_vec();
        self.pending.drain(..HEADER_LEN + len);
        Ok(Some(Decoded { header, body }))
    }
}
