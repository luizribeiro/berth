use std::{
    fmt, io,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use berth_types::Sha256;
use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use sha2::Digest as _;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, ReadBuf},
    sync::oneshot,
    time::timeout,
};

const CHUNK: usize = 64 << 10;

trait Source: AsyncRead + AsyncSeek + Send + Unpin {}

impl<T: AsyncRead + AsyncSeek + Send + Unpin> Source for T {}

/// The body of a large request. It is read twice, because the proof is sent before the body and
/// already holds its digest.
pub struct Upload {
    source: Box<dyn Source>,
    len: u64,
    sha256: Sha256,
}

impl Upload {
    pub async fn new(
        source: impl AsyncRead + AsyncSeek + Send + Unpin + 'static,
    ) -> io::Result<Self> {
        let mut source = Box::new(source);
        source.rewind().await?;
        let mut hasher = sha2::Sha256::default();
        let mut buffer = vec![0; CHUNK];
        let mut len = 0;
        loop {
            let read = source.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            len += read as u64;
        }
        Ok(Self {
            source,
            len,
            sha256: Sha256::new(hasher.finalize().into()),
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn sha256(&self) -> Sha256 {
        self.sha256
    }

    /// The body for one attempt, and a way to get the upload back for another.
    pub(crate) async fn start(mut self) -> io::Result<(UploadBody, Returned)> {
        self.source.rewind().await?;
        let (give_back, returned) = oneshot::channel();
        let body = UploadBody {
            remaining: self.len,
            sending: Some((self, give_back)),
            buffer: vec![0; CHUNK],
        };
        Ok((body, Returned(returned)))
    }
}

impl fmt::Debug for Upload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upload")
            .field("len", &self.len)
            .field("sha256", &self.sha256)
            .finish_non_exhaustive()
    }
}

/// Resolves once the connection has let go of the body.
pub(crate) struct Returned(oneshot::Receiver<Upload>);

impl Returned {
    pub(crate) async fn upload(self) -> Option<Upload> {
        timeout(Duration::from_secs(5), self.0).await.ok()?.ok()
    }
}

pub(crate) struct UploadBody {
    /// Taken only when the body is dropped.
    sending: Option<(Upload, oneshot::Sender<Upload>)>,
    remaining: u64,
    buffer: Vec<u8>,
}

impl Body for UploadBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let this = &mut *self;
        let Some((upload, _)) = this.sending.as_mut().filter(|_| this.remaining > 0) else {
            return Poll::Ready(None);
        };
        let wanted = usize::try_from(this.remaining).map_or(CHUNK, |rest| rest.min(CHUNK));
        let mut chunk = ReadBuf::new(&mut this.buffer[..wanted]);
        ready!(Pin::new(&mut upload.source).poll_read(cx, &mut chunk))?;
        let data = Bytes::copy_from_slice(chunk.filled());
        if data.is_empty() {
            let error = io::Error::new(io::ErrorKind::UnexpectedEof, "the upload became shorter");
            return Poll::Ready(Some(Err(error)));
        }
        this.remaining -= data.len() as u64;
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

impl Drop for UploadBody {
    fn drop(&mut self) {
        if let Some((upload, give_back)) = self.sending.take() {
            // Nobody waits for it after a request that was not repeated.
            drop(give_back.send(upload));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use http_body_util::BodyExt;

    use super::*;

    #[tokio::test]
    async fn an_upload_can_be_sent_again_from_the_start() {
        let content: Vec<u8> = (0..CHUNK + 7).map(|n| n as u8).collect();
        let mut upload = Upload::new(Cursor::new(content.clone())).await.unwrap();
        assert_eq!(upload.len(), content.len() as u64);
        assert_eq!(upload.sha256(), Sha256::of(&content));
        for _ in 0..2 {
            let (mut body, returned) = upload.start().await.unwrap();
            assert_eq!(body.size_hint().exact(), Some(content.len() as u64));
            body.frame().await.unwrap().unwrap();
            drop(body);
            upload = returned.upload().await.unwrap();
        }
        let (body, _) = upload.start().await.unwrap();
        assert_eq!(body.collect().await.unwrap().to_bytes(), content);
    }

    #[tokio::test]
    async fn a_file_that_shrinks_is_not_sent_as_complete() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(10).unwrap();
        let handle = tokio::fs::File::from_std(file.try_clone().unwrap());
        let (body, _) = Upload::new(handle).await.unwrap().start().await.unwrap();
        file.set_len(4).unwrap();
        assert!(body.collect().await.is_err());
    }
}
