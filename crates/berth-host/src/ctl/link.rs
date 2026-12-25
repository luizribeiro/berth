use std::{
    collections::VecDeque,
    io::{self, IoSlice},
    mem::MaybeUninit,
    os::fd::BorrowedFd,
    sync::Arc,
};

use berth_vmm_proto::{Decoded, FrameDecoder, FrameError, MAX_FDS, Message, encode};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use tokio::{io::Interest, net::UnixStream};

use super::fds::{Closer, ReceivedFd, Socket};

const READ_SIZE: usize = 16 << 10;
const FDS: usize = MAX_FDS as usize;

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the connection was closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("the peer sent more descriptors than it announced")]
    StrayDescriptors,
    #[error("the peer announced descriptors that it did not send")]
    MissingDescriptors,
}

/// Both directions of a control socket. The two ends of the protocol share it.
pub fn split(socket: UnixStream) -> (FrameReader, FrameWriter) {
    split_with(socket, Closer::default())
}

pub(super) fn split_with(socket: UnixStream, closer: Closer) -> (FrameReader, FrameWriter) {
    let socket = Arc::new(Socket::new(socket, closer));
    let reader = FrameReader {
        socket: Arc::clone(&socket),
        decoder: FrameDecoder::default(),
        fds: VecDeque::new(),
    };
    (reader, FrameWriter { socket })
}

/// Holds at most one frame and its descriptors, whatever the peer sends.
pub struct FrameReader {
    socket: Arc<Socket>,
    decoder: FrameDecoder,
    /// In the order they came, which is the order of their frames.
    fds: VecDeque<ReceivedFd>,
}

impl FrameReader {
    /// Cancel safe. After an error the connection must be closed.
    pub async fn read(&mut self) -> Result<(Decoded, Vec<ReceivedFd>), LinkError> {
        loop {
            if let Some(decoded) = self.decoder.take()? {
                let count = usize::from(decoded.header.nfds);
                if self.fds.len() < count {
                    return Err(LinkError::MissingDescriptors);
                }
                return Ok((decoded, self.fds.drain(..count).collect()));
            }
            // What is left can only belong to the frame that has begun.
            if self.fds.len() > FDS || (self.decoder.is_empty() && !self.fds.is_empty()) {
                return Err(LinkError::StrayDescriptors);
            }
            self.fill().await?;
        }
    }

    async fn fill(&mut self) -> Result<(), LinkError> {
        let mut buffer = [0; READ_SIZE];
        let Self { socket, fds, .. } = self;
        socket.closer().ready().await;
        let count = socket
            .stream()?
            .async_io(Interest::READABLE, || socket.receive(&mut buffer, fds))
            .await?;
        if count == 0 {
            return Err(LinkError::Closed);
        }
        self.decoder.push(&buffer[..count]);
        Ok(())
    }
}

pub struct FrameWriter {
    socket: Arc<Socket>,
}

impl FrameWriter {
    /// Not cancel safe: a frame that was cut off breaks the connection.
    pub async fn write(
        &mut self,
        message: &impl Message,
        fds: &[BorrowedFd<'_>],
    ) -> Result<(), LinkError> {
        self.write_frame(&encode(message)?, fds).await
    }

    /// For frames that were encoded before.
    pub async fn write_frame(
        &mut self,
        frame: &[u8],
        fds: &[BorrowedFd<'_>],
    ) -> Result<(), LinkError> {
        let mut rest = frame;
        while !rest.is_empty() {
            // The descriptors ride with the first byte.
            let fds = if rest.len() == frame.len() { fds } else { &[] };
            let stream = self.socket.stream()?;
            let sent = stream
                .async_io(Interest::WRITABLE, || {
                    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
                    let mut control = SendAncillaryBuffer::new(&mut space);
                    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
                    let parts = [IoSlice::new(rest)];
                    Ok(sendmsg(stream, &parts, &mut control, flags)?)
                })
                .await?;
            rest = &rest[sent..];
        }
        Ok(())
    }
}
