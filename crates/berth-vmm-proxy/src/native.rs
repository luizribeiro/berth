//! Connections to the VMM's own control sockets.

use std::{io, path::PathBuf, time::Duration};

use berth_translate::{ChannelId, Codec, CodecError};
use berth_types::Millis;
use berth_vmm_proto::{BudgetMeter, CloseReason, GuestBudget};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::{
        mpsc::{self, error::TrySendError},
        watch,
    },
    time::{sleep, timeout},
};

use crate::{clock::Clock, tasks::Task};

const CONNECT_TIME: Duration = Duration::from_secs(5);
/// How long the VMM may leave a message unread.
const WRITE_TIME: Duration = Duration::from_secs(30);
/// How long the start waits for the console, whose first output would be lost otherwise.
const CONSOLE_TIME: Duration = Duration::from_secs(1);
const PIECE: usize = 16 << 10;
/// More than a VMM has to say. What is beyond that waits in its own buffers, so a VMM that was taken
/// over cannot keep berthd busy.
const MESSAGES: GuestBudget = GuestBudget {
    requests_per_second: 100,
    burst: 500,
    concurrent: 1,
};
const MAX_QUEUE: usize = 256;

pub struct NativeNotice<N> {
    pub channel: ChannelId,
    /// Of the [`Link`] that it comes from.
    pub serial: u64,
    pub event: NativeEvent<N>,
}

pub enum NativeEvent<N> {
    Connected,
    Message(N),
    Closed(CloseReason),
}

/// Ends when it is dropped.
pub struct Link<N> {
    pub serial: u64,
    messages: mpsc::Sender<N>,
    _task: Task,
}

pub struct Target {
    pub channel: ChannelId,
    pub serial: u64,
    pub socket: PathBuf,
    pub after: Millis,
    /// Whether somebody reads the console.
    pub console: Option<watch::Receiver<bool>>,
}

impl<N: Send + 'static> Link<N> {
    pub fn start<C>(
        target: Target,
        clock: Clock,
        notices: mpsc::Sender<NativeNotice<C::In>>,
    ) -> Self
    where
        C: Codec<Out = N> + Send,
        C::In: Send + 'static,
    {
        let (messages, queue) = mpsc::channel(MAX_QUEUE);
        let serial = target.serial;
        let task = Task::spawn(async move {
            let (channel, serial) = (target.channel, target.serial);
            let notice = |event| NativeNotice {
                channel,
                serial,
                event,
            };
            let notify = async |event| {
                let sent = notices.send(notice(event)).await;
                sent.map_err(|_| CloseReason::Requested)
            };
            let end = run::<C, _>(target, queue, clock, notify).await;
            let reason = end.err().unwrap_or(CloseReason::Requested);
            let _ = notices.send(notice(NativeEvent::Closed(reason))).await;
        });
        Self {
            serial,
            messages,
            _task: task,
        }
    }

    /// `false` for a VMM that is too slow. One that has hung up loses the message, and the notice of
    /// that is on its way.
    #[must_use]
    pub fn send(&self, message: N) -> bool {
        !matches!(self.messages.try_send(message), Err(TrySendError::Full(_)))
    }
}

async fn run<C: Codec, F: Future<Output = Result<(), CloseReason>>>(
    target: Target,
    mut queue: mpsc::Receiver<C::Out>,
    clock: Clock,
    notify: impl Fn(NativeEvent<C::In>) -> F,
) -> Result<(), CloseReason> {
    sleep(Duration::from_millis(target.after.0)).await;
    if let Some(mut console) = target.console {
        let _ = timeout(CONSOLE_TIME, console.wait_for(|connected| *connected)).await;
    }
    let stream = timeout(CONNECT_TIME, UnixStream::connect(&target.socket)).await;
    let stream = stream.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
    let (mut reader, mut writer) = stream.map_err(|error| lost(&error))?.into_split();
    notify(NativeEvent::Connected).await?;

    let mut codec = C::default();
    let mut encoder = C::default();
    let input = async {
        let mut buffer = vec![0; PIECE];
        let mut meter = BudgetMeter::new(MESSAGES, clock.now());
        let mut messages = Vec::new();
        loop {
            let count = reader
                .read(&mut buffer)
                .await
                .map_err(|error| lost(&error))?;
            if count == 0 {
                return Err(CloseReason::PeerClosed);
            }
            let decoded = codec.decode(&buffer[..count], &mut messages);
            for message in messages.drain(..) {
                while !meter.spend(clock.now(), 1) {
                    sleep(Duration::from_millis(10)).await;
                }
                notify(NativeEvent::Message(message)).await?;
            }
            decoded.map_err(|error: CodecError| CloseReason::Protocol(error.to_string()))?;
        }
    };
    let output = async {
        let mut bytes = Vec::new();
        while let Some(message) = queue.recv().await {
            bytes.clear();
            encoder.encode(&message, &mut bytes);
            let written = timeout(WRITE_TIME, writer.write_all(&bytes)).await;
            let written = written.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
            written.map_err(|error| lost(&error))?;
        }
        Ok(())
    };
    tokio::select! {
        end = input => end,
        end = output => end,
    }
}

fn lost(error: &io::Error) -> CloseReason {
    CloseReason::Io(error.to_string())
}

#[cfg(test)]
mod tests {
    use berth_backend_fake::{FakeCodec, FakeIn, FakeOut, FakeRequest};
    use tokio::net::UnixListener;

    use super::*;

    type Notices = mpsc::Receiver<NativeNotice<FakeIn>>;

    const STATUS: FakeOut = FakeOut {
        serial: 0,
        request: FakeRequest::Status,
    };

    fn link(listener: &UnixListener) -> (Link<FakeOut>, Notices) {
        let address = listener.local_addr().unwrap();
        let target = Target {
            channel: ChannelId::Control,
            serial: 1,
            socket: address.as_pathname().unwrap().to_owned(),
            after: Millis(0),
            console: None,
        };
        let (sender, notices) = mpsc::channel(8);
        let link = Link::start::<FakeCodec>(target, Clock::start(), sender);
        (link, notices)
    }

    /// The hub may have something to say before it has heard of the end.
    #[tokio::test]
    async fn a_vmm_that_hung_up_is_not_called_slow() {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(directory.path().join("s")).unwrap();
        let (link, mut notices) = link(&listener);
        drop(listener.accept().await.unwrap());
        link.messages.closed().await;
        assert!(link.send(STATUS));
        let connected = notices.recv().await.unwrap().event;
        assert!(matches!(connected, NativeEvent::Connected));
        let closed = notices.recv().await.unwrap().event;
        assert!(matches!(
            closed,
            NativeEvent::Closed(CloseReason::PeerClosed)
        ));
    }

    #[tokio::test]
    async fn a_vmm_that_does_not_read_is() {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(directory.path().join("s")).unwrap();
        let (link, _notices) = link(&listener);
        let _stream = listener.accept().await.unwrap();
        let sent = (0..100_000).take_while(|_| link.send(STATUS)).count();
        assert_eq!(sent, MAX_QUEUE);
    }
}
