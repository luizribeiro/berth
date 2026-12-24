use std::{
    collections::VecDeque,
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

use berth_vmm_proto::{Decoded, FrameDecoder, FrameError, MAX_FDS, Message, encode};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use tokio::{io::Interest, net::UnixStream};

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
    let socket = Arc::new(socket);
    let reader = FrameReader {
        socket: Arc::clone(&socket),
        decoder: FrameDecoder::default(),
        fds: VecDeque::new(),
    };
    (reader, FrameWriter { socket })
}

/// Holds at most one frame and its descriptors, whatever the peer sends.
pub struct FrameReader {
    socket: Arc<UnixStream>,
    decoder: FrameDecoder,
    /// In the order they came, which is the order of their frames.
    fds: VecDeque<OwnedFd>,
}

impl FrameReader {
    /// Cancel safe. After an error the connection must be closed.
    pub async fn read(&mut self) -> Result<(Decoded, Vec<OwnedFd>), LinkError> {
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
        let (decoder, fds) = (&mut self.decoder, &mut self.fds);
        let message = self
            .socket
            .async_io(Interest::READABLE, || {
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
                let mut control = RecvAncillaryBuffer::new(&mut space);
                let message = recvmsg(
                    &self.socket,
                    &mut [IoSliceMut::new(&mut buffer)],
                    &mut control,
                    RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
                )?;
                for part in control.drain() {
                    if let RecvAncillaryMessage::ScmRights(received) = part {
                        fds.extend(received);
                    }
                }
                Ok(message)
            })
            .await?;
        if message.flags.contains(ReturnFlags::CTRUNC) {
            return Err(LinkError::StrayDescriptors);
        }
        if message.bytes == 0 {
            return Err(LinkError::Closed);
        }
        decoder.push(&buffer[..message.bytes]);
        Ok(())
    }
}

pub struct FrameWriter {
    socket: Arc<UnixStream>,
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
            let sent = self
                .socket
                .async_io(Interest::WRITABLE, || {
                    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
                    let mut control = SendAncillaryBuffer::new(&mut space);
                    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
                    let parts = [IoSlice::new(rest)];
                    Ok(sendmsg(self.socket.as_fd(), &parts, &mut control, flags)?)
                })
                .await?;
            rest = &rest[sent..];
        }
        Ok(())
    }
}
