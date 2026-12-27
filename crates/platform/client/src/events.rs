use std::marker::PhantomData;

use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use hyper::body::Body;
use serde::de::DeserializeOwned;

use crate::ClientError;

const MAX_LINE: usize = 1 << 20;

/// One JSON document per line, as they happen. Dropping it ends the request.
pub struct EventStream<R, B = hyper::body::Incoming> {
    body: B,
    buffer: BytesMut,
    /// No line ends before this offset.
    searched: usize,
    _events: PhantomData<fn() -> R>,
}

impl<R, B> EventStream<R, B>
where
    R: DeserializeOwned,
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    pub(crate) fn new(body: B) -> Self {
        Self {
            body,
            buffer: BytesMut::new(),
            searched: 0,
            _events: PhantomData,
        }
    }

    /// `None` once the server has ended the stream. Cancel safe.
    pub async fn next(&mut self) -> Result<Option<R>, ClientError> {
        loop {
            let newline = self.buffer[self.searched..]
                .iter()
                .position(|&b| b == b'\n');
            if let Some(newline) = newline {
                let line = self.buffer.split_to(self.searched + newline + 1);
                self.searched = 0;
                if line.trim_ascii().is_empty() {
                    continue;
                }
                return serde_json::from_slice(&line)
                    .map(Some)
                    .map_err(|error| ClientError::Reply(error.to_string()));
            }
            self.searched = self.buffer.len();
            if self.searched > MAX_LINE {
                return Err(ClientError::Reply("an event that is too large".into()));
            }
            match self.body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.buffer.extend_from_slice(data);
                    }
                }
                Some(Err(error)) => return Err(ClientError::Lost(error.to_string())),
                None if self.buffer.is_empty() => return Ok(None),
                None => return Err(ClientError::Lost("in the middle of an event".into())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http_body_util::StreamBody;
    use hyper::body::Frame;

    use super::*;

    fn events(
        parts: &[&'static str],
    ) -> EventStream<u32, impl Body<Data = Bytes, Error = Infallible> + use<>> {
        let frames: Vec<_> = parts
            .iter()
            .map(|part| Ok(Frame::data(Bytes::from_static(part.as_bytes()))))
            .collect();
        EventStream::new(StreamBody::new(futures_util::stream::iter(frames)))
    }

    #[tokio::test]
    async fn lines_are_found_however_they_are_cut() {
        for parts in [
            &["1\n22\n"][..],
            &["1", "\n2", "2", "\n"],
            &["1\n\n", "22\n"],
        ] {
            let mut events = events(parts);
            assert_eq!(events.next().await.unwrap(), Some(1));
            assert_eq!(events.next().await.unwrap(), Some(22));
            assert_eq!(events.next().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn a_line_that_breaks_off_is_an_error() {
        let mut events = events(&["1\n2"]);
        assert_eq!(events.next().await.unwrap(), Some(1));
        assert!(matches!(events.next().await, Err(ClientError::Lost(_))));
    }

    #[tokio::test]
    async fn a_line_without_end_is_not_collected_for_ever() {
        let part: &'static str = "1".repeat(MAX_LINE / 2).leak();
        let mut events = events(&[part; 8]);
        assert!(matches!(events.next().await, Err(ClientError::Reply(_))));
    }
}
