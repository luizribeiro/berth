//! The frames that a guest sends after an upgrade. Their headers are checked here, and their payload
//! is passed on.

use berth_api::MAX_MESSAGE;

/// RFC 6455, section 5.5.
const MAX_CONTROL: u64 = 125;
const CONTINUATION: u8 = 0;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

#[derive(Debug, Default)]
pub struct FrameFilter {
    /// As much as there is of the next frame's header.
    header: Vec<u8>,
    /// How much of the current frame's payload is still to come.
    left: usize,
    /// The size so far of a message that goes on in another frame.
    message: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Broken;

impl FrameFilter {
    /// Appends to `out` what may go on. After an error the connection must be closed.
    pub fn filter(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> Result<(), Broken> {
        while let [first, rest @ ..] = bytes {
            if self.left > 0 {
                let (payload, rest) = bytes.split_at(self.left.min(bytes.len()));
                self.left -= payload.len();
                out.extend_from_slice(payload);
                bytes = rest;
                continue;
            }
            self.header.push(*first);
            bytes = rest;
            if let Some(length) = self.read_header()? {
                self.left = usize::try_from(length).map_err(|_| Broken)?;
                out.append(&mut self.header);
            }
        }
        Ok(())
    }

    /// The length of the payload, once the header is complete.
    fn read_header(&mut self) -> Result<Option<u64>, Broken> {
        let [first, second, extended @ ..] = self.header.as_slice() else {
            return Ok(None);
        };
        let (is_last, reserved, opcode) = (first & 0x80 != 0, first & 0x70, first & 0x0f);
        let (is_masked, short) = (second & 0x80 != 0, u64::from(second & 0x7f));
        if reserved != 0 || !is_masked {
            return Err(Broken);
        }
        let size = match short {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        // The mask comes after the length.
        let Some((length, _mask)) = extended.split_at_checked(size) else {
            return Ok(None);
        };
        if extended.len() < size + 4 {
            return Ok(None);
        }
        let long = length
            .iter()
            .fold(0, |length, byte| length << 8 | u64::from(*byte));
        let length = match size {
            0 => short,
            2 if long > MAX_CONTROL => long,
            8 if long > u64::from(u16::MAX) => long,
            _ => return Err(Broken),
        };
        let started = match opcode {
            CLOSE | PING | PONG if is_last && length <= MAX_CONTROL => return Ok(Some(length)),
            TEXT | BINARY if self.message.is_none() => 0,
            CONTINUATION => self.message.ok_or(Broken)?,
            _ => return Err(Broken),
        };
        let message = started.checked_add(length).ok_or(Broken)?;
        if message > MAX_MESSAGE as u64 {
            return Err(Broken);
        }
        self.message = (!is_last).then_some(message);
        Ok(Some(length))
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    /// A masked frame. The mask is all zeros, so the payload is what it says.
    fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        match payload.len() {
            length @ ..126 => frame.push(0x80 | length as u8),
            length @ ..0x1_0000 => {
                frame.push(0x80 | 126);
                frame.extend((length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend((length as u64).to_be_bytes());
            }
        }
        frame.extend([0; 4]);
        frame.extend(payload);
        frame
    }

    fn filter(bytes: &[u8]) -> Result<Vec<u8>, Broken> {
        let mut out = Vec::new();
        FrameFilter::default().filter(bytes, &mut out)?;
        Ok(out)
    }

    #[test]
    fn ordinary_messages_pass_unchanged() {
        let messages = [
            frame(0x82, b"\0ls\n"),
            frame(0x82, &vec![7; MAX_MESSAGE]),
            // A message in two parts, with a ping between them.
            frame(0x02, &[1; 200]),
            frame(0x89, b"hello"),
            frame(0x80, &[2; 200]),
            frame(0x81, b"text"),
            frame(0x88, &[3, 0xe8]),
        ]
        .concat();
        assert_eq!(filter(&messages), Ok(messages));
    }

    #[test]
    fn frames_that_break_the_rules_end_the_connection() {
        let mut unmasked = frame(0x82, b"x");
        unmasked[1] &= 0x7f;
        let mut padded = vec![0x82, 0x80 | 126, 0, 5];
        padded.extend([0; 9]);
        let mut huge = vec![0x82, 0x80 | 127];
        huge.extend(u64::MAX.to_be_bytes());
        huge.extend([0; 4]);
        for (name, bytes) in [
            ("no mask", unmasked),
            ("a reserved bit", frame(0xc2, b"x")),
            ("an unknown opcode", frame(0x83, b"x")),
            ("a length in too many bytes", padded),
            ("a huge length", huge),
            (
                "a message that is too large",
                frame(0x82, &vec![0; MAX_MESSAGE + 1]),
            ),
            ("a ping in parts", frame(0x09, b"x")),
            ("a long ping", frame(0x89, &[0; 126])),
            ("the middle without a start", frame(0x80, b"x")),
            (
                "a start in the middle",
                [frame(0x02, b"x"), frame(0x82, b"x")].concat(),
            ),
            (
                "parts that are too large together",
                [frame(0x02, &vec![0; MAX_MESSAGE]), frame(0x80, b"x")].concat(),
            ),
        ] {
            assert_eq!(filter(&bytes), Err(Broken), "{name}");
        }
    }

    proptest! {
        #[test]
        fn the_split_of_the_bytes_does_not_matter(
            frames in vec((any::<u8>(), vec(any::<u8>(), 0..300)), 1..5),
            chunk in 1usize..50,
        ) {
            let bytes: Vec<u8> = frames
                .iter()
                .flat_map(|(first, payload)| frame(*first, payload))
                .collect();
            let whole = filter(&bytes);
            let mut out = Vec::new();
            let mut filter = FrameFilter::default();
            let parts: Result<(), Broken> = bytes
                .chunks(chunk)
                .try_for_each(|part| filter.filter(part, &mut out));
            prop_assert_eq!(parts.map(|()| out), whole);
        }

        #[test]
        fn garbage_never_panics_nor_grows(bytes in vec(any::<u8>(), 0..512)) {
            let mut out = Vec::new();
            let _ = FrameFilter::default().filter(&bytes, &mut out);
            prop_assert!(bytes.starts_with(&out));
        }
    }
}
