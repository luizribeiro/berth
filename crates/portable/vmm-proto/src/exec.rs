//! What the descriptor of an exec stream carries: `u8` channel, `u32` big-endian length, payload.
//! The proxy builds these frames itself, and berthd moves the payloads without decoding them.

use berth_types::StreamChannel;

pub const MAX_EXEC_PAYLOAD: usize = 64 << 10;

const HEADER_LEN: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecFrame {
    /// A [`StreamChannel`].
    pub channel: u8,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExecFrameError {
    #[error("the payload is larger than {MAX_EXEC_PAYLOAD} bytes")]
    TooLarge,
    #[error("unknown channel {0}")]
    UnknownChannel(u8),
}

pub fn encode_exec(channel: u8, payload: &[u8]) -> Result<Vec<u8>, ExecFrameError> {
    if StreamChannel::from_byte(channel).is_none() {
        return Err(ExecFrameError::UnknownChannel(channel));
    }
    if payload.len() > MAX_EXEC_PAYLOAD {
        return Err(ExecFrameError::TooLarge);
    }
    let len = u32::try_from(payload.len()).map_err(|_| ExecFrameError::TooLarge)?;
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.push(channel);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

#[derive(Debug, Default)]
pub struct ExecDecoder {
    pending: Vec<u8>,
    /// How much of `pending` was taken. Moving the rest for each frame would let a peer that sends
    /// tiny ones keep the processor busy.
    taken: usize,
}

impl ExecDecoder {
    /// Take every complete frame before pushing more, or `pending` grows without a limit.
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.drain(..self.taken);
        self.taken = 0;
        self.pending.extend_from_slice(bytes);
    }

    /// `None` when more bytes are needed. After an error the stream must be closed.
    pub fn take(&mut self) -> Result<Option<ExecFrame>, ExecFrameError> {
        let pending = &self.pending[self.taken..];
        let Some((&[channel, a, b, c, d], rest)) = pending.split_first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        if StreamChannel::from_byte(channel).is_none() {
            return Err(ExecFrameError::UnknownChannel(channel));
        }
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        if len > MAX_EXEC_PAYLOAD {
            return Err(ExecFrameError::TooLarge);
        }
        let Some(payload) = rest.get(..len) else {
            return Ok(None);
        };
        let payload = payload.to_vec();
        self.taken += HEADER_LEN + len;
        Ok(Some(ExecFrame { channel, payload }))
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    #[test]
    fn limits_hold_in_both_directions() {
        let payload = vec![0; MAX_EXEC_PAYLOAD + 1];
        assert_eq!(encode_exec(0, &payload), Err(ExecFrameError::TooLarge));
        assert_eq!(encode_exec(4, b""), Err(ExecFrameError::UnknownChannel(4)));
        for (bytes, error) in [
            ([1, 0, 1, 0, 1], ExecFrameError::TooLarge),
            ([4, 0, 0, 0, 0], ExecFrameError::UnknownChannel(4)),
        ] {
            let mut decoder = ExecDecoder::default();
            decoder.push(&bytes);
            assert_eq!(decoder.take(), Err(error));
        }
    }

    proptest! {
        #[test]
        fn frames_survive_any_split(
            frames in vec((0u8..4, vec(any::<u8>(), 0..100)), 0..6),
            chunk in 1usize..64,
        ) {
            let frames: Vec<_> = frames
                .into_iter()
                .map(|(channel, payload)| ExecFrame { channel, payload })
                .collect();
            let bytes: Vec<u8> = frames
                .iter()
                .flat_map(|frame| encode_exec(frame.channel, &frame.payload).unwrap())
                .collect();
            let mut decoder = ExecDecoder::default();
            let mut decoded = Vec::new();
            for part in bytes.chunks(chunk) {
                decoder.push(part);
                decoded.extend(std::iter::from_fn(|| decoder.take().unwrap()));
            }
            prop_assert_eq!(decoded, frames);
        }

        #[test]
        fn garbage_never_panics(bytes in vec(any::<u8>(), 0..256)) {
            let mut decoder = ExecDecoder::default();
            decoder.push(&bytes);
            while let Ok(Some(_)) = decoder.take() {}
        }
    }
}
