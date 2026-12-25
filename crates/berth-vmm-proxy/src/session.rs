//! One client of the control socket.

use std::{
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use berth_host::ctl::{FrameReader, FrameWriter, split};
use berth_translate::SessionId;
use tokio::{net::UnixStream, sync::mpsc, task::JoinHandle, time::timeout};

use crate::{hub::Notice, tasks::Task};

/// How long a client may leave a frame unread.
const WRITE_TIME: Duration = Duration::from_secs(10);
const MAX_FRAMES: usize = 1024;
const MAX_BYTES: usize = 4 << 20;

struct Outgoing {
    frame: Vec<u8>,
    fds: Vec<OwnedFd>,
}

/// The connection ends when this is dropped, at once.
pub struct Session {
    queue: mpsc::Sender<Outgoing>,
    /// Waiting in the queue.
    bytes: Arc<AtomicUsize>,
    task: JoinHandle<()>,
    _guard: Task,
}

impl Session {
    pub fn start(id: SessionId, client: UnixStream, notices: mpsc::Sender<Notice>) -> Self {
        let (reader, writer) = split(client);
        let (queue, frames) = mpsc::channel(MAX_FRAMES);
        let bytes = Arc::new(AtomicUsize::new(0));
        let waiting = Arc::clone(&bytes);
        let task = tokio::spawn(async move {
            tokio::select! {
                () = read(id, reader, &notices) => {}
                () = write(writer, frames, &waiting) => {}
            }
            let _ = notices.send(Notice::Detached(id)).await;
        });
        Self {
            queue,
            bytes,
            _guard: Task::adopt(&task),
            task,
        }
    }

    /// `false` for a client that is too slow. Its connection must be closed.
    #[must_use]
    pub fn send(&self, frame: Vec<u8>, fds: Vec<OwnedFd>) -> bool {
        let size = frame.len();
        let waiting = self.bytes.fetch_add(size, Ordering::Relaxed);
        waiting + size <= MAX_BYTES && self.queue.try_send(Outgoing { frame, fds }).is_ok()
    }

    /// Ends the connection after everything that was sent.
    pub async fn finish(self) {
        let Self {
            queue,
            task,
            _guard,
            ..
        } = self;
        drop(queue);
        let _ = timeout(WRITE_TIME, task).await;
    }
}

async fn read(id: SessionId, mut reader: FrameReader, notices: &mpsc::Sender<Notice>) {
    loop {
        let message = match reader.read().await {
            Ok((frame, _)) => frame.message(),
            Err(error) => {
                tracing::debug!(session = id.0, %error, "a client left");
                return;
            }
        };
        let notice = match message {
            Ok(Some(message)) => Notice::Frame(id, message),
            // From a newer client.
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(session = id.0, %error, "a client broke the protocol");
                return;
            }
        };
        if notices.send(notice).await.is_err() {
            return;
        }
    }
}

async fn write(
    mut writer: FrameWriter,
    mut frames: mpsc::Receiver<Outgoing>,
    waiting: &AtomicUsize,
) {
    while let Some(Outgoing { frame, fds }) = frames.recv().await {
        let fds: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        let written = timeout(WRITE_TIME, writer.write_frame(&frame, &fds)).await;
        if !matches!(written, Ok(Ok(()))) {
            return;
        }
        waiting.fetch_sub(frame.len(), Ordering::Relaxed);
    }
}
