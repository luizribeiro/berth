use serde::{Serialize, de::DeserializeOwned};

pub const HEADER_LEN: usize = 8;
pub const MAX_BODY: usize = 1 << 20;

/// `{ len: u32 BE, reserved: u8, kind: u8, reserved: u16 }`, then `len` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub len: u32,
    pub kind: FrameKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Message,
    /// From a newer release. Skip the body.
    Unknown(u8),
}

impl FrameKind {
    const fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Message,
            other => Self::Unknown(other),
        }
    }

    const fn to_byte(self) -> u8 {
        match self {
            Self::Message => 0,
            Self::Unknown(byte) => byte,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("the frame body is larger than {MAX_BODY} bytes")]
    TooLarge,
    #[error("the frame body is malformed")]
    Malformed,
}

impl Header {
    /// Refuses a frame that is too large before anything of it is read.
    pub fn parse([a, b, c, d, _, kind, _, _]: [u8; HEADER_LEN]) -> Result<Self, FrameError> {
        let len = u32::from_be_bytes([a, b, c, d]);
        if len as usize > MAX_BODY {
            return Err(FrameError::TooLarge);
        }
        Ok(Self {
            len,
            kind: FrameKind::from_byte(kind),
        })
    }

    fn to_bytes(self) -> [u8; HEADER_LEN] {
        let [a, b, c, d] = self.len.to_be_bytes();
        [a, b, c, d, 0, self.kind.to_byte(), 0, 0]
    }
}

/// A message of the control socket.
pub trait Message: Serialize + DeserializeOwned {
    /// `false` for a message that only a newer release knows.
    fn is_known(&self) -> bool;
}

pub fn encode(message: &impl Message) -> Result<Vec<u8>, FrameError> {
    if !message.is_known() {
        return Err(FrameError::Malformed);
    }
    let mut frame = vec![0; HEADER_LEN];
    serde_json::to_writer(&mut frame, message).map_err(|_| FrameError::Malformed)?;
    let len = frame.len() - HEADER_LEN;
    if len > MAX_BODY {
        return Err(FrameError::TooLarge);
    }
    let header = Header {
        len: u32::try_from(len).map_err(|_| FrameError::TooLarge)?,
        kind: FrameKind::Message,
    };
    frame[..HEADER_LEN].copy_from_slice(&header.to_bytes());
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
        serde_json::from_slice(&self.body).map_err(|_| FrameError::Malformed)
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
