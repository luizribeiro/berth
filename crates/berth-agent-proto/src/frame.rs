use berth_types::StreamChannel;
use serde::{Serialize, de::DeserializeOwned};

/// Limit for the kind byte and the payload together.
pub const MAX_FRAME: usize = 1 << 20;

const LENGTH: usize = 4;

/// `u32` big-endian length of what follows, `u8` kind, payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Stdin = StreamChannel::Stdin as u8,
    Stdout = StreamChannel::Stdout as u8,
    Stderr = StreamChannel::Stderr as u8,
    Json = StreamChannel::Control as u8,
}

impl FrameKind {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match StreamChannel::from_byte(byte) {
            Some(StreamChannel::Stdin) => Some(Self::Stdin),
            Some(StreamChannel::Stdout) => Some(Self::Stdout),
            Some(StreamChannel::Stderr) => Some(Self::Stderr),
            Some(StreamChannel::Control) => Some(Self::Json),
            None => None,
        }
    }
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

impl Frame {
    /// The message in a JSON frame. A data frame is not a message.
    pub fn message<T: DeserializeOwned>(&self) -> Result<T, FrameError> {
        if self.kind != FrameKind::Json {
            return Err(FrameError::Malformed);
        }
        serde_json::from_slice(&self.payload).map_err(|_| FrameError::Malformed)
    }
}

pub fn encode(kind: FrameKind, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    let length = 1 + payload.len();
    if length > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let prefix = u32::try_from(length).map_err(|_| FrameError::TooLarge)?;
    let mut frame = Vec::with_capacity(LENGTH + length);
    frame.extend_from_slice(&prefix.to_be_bytes());
    frame.push(kind as u8);
    frame.extend_from_slice(payload);
    Ok(frame)
}

pub fn encode_message(message: &impl Serialize) -> Result<Vec<u8>, FrameError> {
    let payload = serde_json::to_vec(message).map_err(|_| FrameError::Malformed)?;
    encode(FrameKind::Json, &payload)
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
    /// How much of `pending` was taken. Moving the rest for each frame would let a peer that sends
    /// tiny ones keep the processor busy.
    taken: usize,
}

impl FrameDecoder {
    /// Take every complete frame before pushing more, or `pending` grows without a limit.
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.drain(..self.taken);
        self.taken = 0;
        self.pending.extend_from_slice(bytes);
    }

    /// `None` when more bytes are needed. After an error the connection must be closed.
    pub fn take(&mut self) -> Result<Option<Frame>, FrameError> {
        let pending = &self.pending[self.taken..];
        let Some((prefix, rest)) = pending.split_first_chunk::<LENGTH>() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(*prefix) as usize;
        if length > MAX_FRAME {
            return Err(FrameError::TooLarge);
        }
        if length == 0 {
            return Err(FrameError::Malformed);
        }
        let Some(&kind) = rest.first() else {
            return Ok(None);
        };
        let kind = FrameKind::from_byte(kind).ok_or(FrameError::UnknownKind(kind))?;
        let Some(payload) = rest.get(1..length) else {
            return Ok(None);
        };
        let payload = payload.to_vec();
        self.taken += LENGTH + length;
        Ok(Some(Frame { kind, payload }))
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;
    use crate::{FromAgent, StreamOpen, ToAgent};

    fn kind() -> impl Strategy<Value = FrameKind> {
        (0u8..4).prop_map(|byte| FrameKind::from_byte(byte).unwrap())
    }

    #[test]
    fn the_layout_is_fixed() {
        assert_eq!(
            encode(FrameKind::Stdout, b"hi").unwrap(),
            [0, 0, 0, 3, 1, b'h', b'i']
        );
    }

    #[test]
    fn a_frame_that_is_too_large_is_refused_before_it_arrives() {
        assert_eq!(
            encode(FrameKind::Stdin, &vec![0; MAX_FRAME]),
            Err(FrameError::TooLarge)
        );
        let mut decoder = FrameDecoder::default();
        decoder.push(&(MAX_FRAME as u32 + 1).to_be_bytes());
        assert_eq!(decoder.take(), Err(FrameError::TooLarge));
    }

    #[test]
    fn frames_without_a_known_kind_are_refused() {
        for (bytes, error) in [
            (&[0, 0, 0, 0][..], FrameError::Malformed),
            (&[0, 0, 0, 1, 9][..], FrameError::UnknownKind(9)),
        ] {
            let mut decoder = FrameDecoder::default();
            decoder.push(bytes);
            assert_eq!(decoder.take(), Err(error));
        }
    }

    proptest! {
        #[test]
        fn frames_survive_any_split(
            frames in vec((kind(), vec(any::<u8>(), 0..200)), 0..6),
            chunk in 1usize..64,
        ) {
            let bytes: Vec<u8> = frames
                .iter()
                .flat_map(|(kind, payload)| encode(*kind, payload).unwrap())
                .collect();
            let mut decoder = FrameDecoder::default();
            let mut decoded = Vec::new();
            for part in bytes.chunks(chunk) {
                decoder.push(part);
                while let Some(frame) = decoder.take().unwrap() {
                    decoded.push((frame.kind, frame.payload));
                }
            }
            prop_assert_eq!(decoded, frames);
        }

        #[test]
        fn garbage_never_panics(bytes in vec(any::<u8>(), 0..512)) {
            let mut decoder = FrameDecoder::default();
            decoder.push(&bytes);
            while let Ok(Some(frame)) = decoder.take() {
                let _ = frame.message::<FromAgent>();
            }
            let frame = Frame { kind: FrameKind::Json, payload: bytes };
            let _ = frame.message::<FromAgent>();
            let _ = frame.message::<ToAgent>();
            let _ = frame.message::<StreamOpen>();
        }
    }
}
