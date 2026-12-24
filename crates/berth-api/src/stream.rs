/// Larger messages, and all text frames, close the stream.
pub const MAX_MESSAGE: usize = 64 << 10;

/// The first byte of every binary WebSocket message on console, exec and connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamChannel {
    Stdin = 0,
    Stdout = 1,
    Stderr = 2,
    /// A [`berth_types::StreamControl`] as JSON.
    Control = 3,
}

impl StreamChannel {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Stdin),
            1 => Some(Self::Stdout),
            2 => Some(Self::Stderr),
            3 => Some(Self::Control),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_parse_from_their_own_byte_only() {
        for channel in [
            StreamChannel::Stdin,
            StreamChannel::Stdout,
            StreamChannel::Stderr,
            StreamChannel::Control,
        ] {
            assert_eq!(StreamChannel::from_byte(channel as u8), Some(channel));
        }
        assert_eq!(StreamChannel::from_byte(4), None);
    }
}
