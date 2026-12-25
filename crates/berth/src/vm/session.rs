//! A person or a script on one side, and a guest on the other.

use std::{future::pending, io, pin::pin, rc::Rc, time::Duration};

use anyhow::Context as _;
use berth_api::StreamChannel;
use berth_client::{ApiStream, ClientError, StreamReceiver, StreamSender};
use berth_types::StreamControl;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    signal::unix::{Signal, SignalKind, signal},
    sync::{Semaphore, mpsc},
    time::timeout,
};

use crate::{
    output,
    terminal::{self, Escape, RawTerminal},
};

const BUFFER: u32 = 16 << 10;
/// How much input waits for a guest that does not read. Enough for a large paste.
const OUTBOX: usize = 1 << 20;
/// How long the other side may take to hear that this one is leaving.
const FAREWELL: Duration = Duration::from_secs(1);

pub struct Session {
    pub escape: Escape,
    /// Whether standard input is read at all.
    pub input: bool,
    /// Whether the other side runs a command, which can end its input, get signals and change the
    /// size of its terminal.
    pub command: bool,
    pub terminal: Option<RawTerminal>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The other side closed the stream.
    Closed,
    /// The command ended with this exit code, by the rules of a shell.
    Exited(u8),
    /// The escape key was used.
    Left,
    /// This process got a signal that ends it.
    Signal(i32),
}

/// What was typed and has not reached the guest. Typing goes on while a guest does not read, because
/// the escape key has to work then too.
struct Outbox {
    queue: mpsc::UnboundedSender<(StreamChannel, Vec<u8>)>,
    /// The bytes that still fit in.
    room: Rc<Semaphore>,
}

impl Outbox {
    /// Returns `false` if there is no room.
    fn type_in(&self, data: Vec<u8>) -> bool {
        let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
        match self.room.try_acquire_many(size) {
            Ok(taken) => taken.forget(),
            Err(_) => return false,
        }
        self.queue.send((StreamChannel::Stdin, data)).is_ok()
    }

    fn control(&self, message: &StreamControl) {
        if let Ok(json) = serde_json::to_vec(message) {
            let _ = self.queue.send((StreamChannel::Control, json));
        }
    }

    /// Whether anything can still arrive.
    fn is_open(&self) -> bool {
        !self.room.is_closed()
    }

    /// Waits until a full buffer fits in.
    async fn wait_for_room(&self) {
        let _ = self.room.acquire_many(BUFFER).await;
    }
}

/// Passes on what is typed until the outbox is dropped, and then says goodbye.
async fn deliver(
    mut sender: StreamSender,
    mut queue: mpsc::UnboundedReceiver<(StreamChannel, Vec<u8>)>,
    room: Rc<Semaphore>,
) {
    while let Some((channel, data)) = queue.recv().await {
        let size = data.len();
        if sender.send(channel, data.into()).await.is_err() {
            // The receiver finds out why, after the last output.
            room.close();
            return pending().await;
        }
        if channel == StreamChannel::Stdin {
            room.add_permits(size);
        }
    }
    let _ = sender.close().await;
}

impl Session {
    /// Gives the terminal back before it returns.
    pub async fn run(mut self, stream: ApiStream) -> anyhow::Result<End> {
        // Before any output: whoever sees some may send a signal at once, and one that nobody
        // listens for would leave the terminal as it is.
        let mut signals = Signals::new().context("listening for signals")?;
        let (sender, receiver) = stream.split();
        let (queue, typed) = mpsc::unbounded_channel();
        let room = Rc::new(Semaphore::new(OUTBOX));
        let outbox = Outbox {
            queue,
            room: room.clone(),
        };
        let mut terminal = self.terminal.take();
        let mut lost = 0;
        let mut delivery = pin!(deliver(sender, typed, room));
        let end = {
            let input = self.read(&mut signals, &outbox, &mut lost);
            let output = receive(receiver, &mut terminal);
            // Output first: when both are ready, what the guest said last is not lost.
            tokio::select! {
                biased;
                end = output => end,
                end = input => end,
                () = &mut delivery => Ok(End::Closed),
            }
        };
        drop(terminal);
        drop(outbox);
        if matches!(end, Ok(End::Left | End::Signal(_))) {
            let _ = timeout(FAREWELL, delivery).await;
        }
        if lost > 0 {
            output::explain(format!(
                "\nthe guest did not read its input, so at least {lost} bytes of it are lost"
            ));
        }
        end
    }

    /// Never waits for the guest, so a key or a signal that ends the session always does.
    async fn read(
        &mut self,
        signals: &mut Signals,
        outbox: &Outbox,
        lost: &mut usize,
    ) -> anyhow::Result<End> {
        let mut resized = signal(SignalKind::window_change())?;
        let mut stdin = tokio::io::stdin();
        let mut buffer = vec![0; BUFFER as usize];
        let mut reading = self.input;
        let mut warned = false;
        if !self.input && self.command {
            outbox.control(&StreamControl::StdinEof);
        }
        // Without an escape key nothing in the input is for this program, so it can wait.
        let can_wait = !self.escape.is_on();
        loop {
            let next = async {
                if can_wait {
                    outbox.wait_for_room().await;
                }
                stdin.read(&mut buffer).await
            };
            tokio::select! {
                read = next, if reading => {
                    // A terminal that is gone also ends the input.
                    let read = read.unwrap_or(0);
                    if read == 0 {
                        reading = false;
                        if self.command {
                            outbox.control(&StreamControl::StdinEof);
                        }
                        continue;
                    }
                    let typed = self.escape.feed(&buffer[..read]);
                    let size = typed.send.len();
                    let fits = size == 0 || outbox.type_in(typed.send);
                    if typed.leave {
                        return Ok(End::Left);
                    }
                    reading = outbox.is_open();
                    if reading && !fits {
                        *lost += size;
                    }
                }
                Some(()) = resized.recv(), if self.command => {
                    if let Some(size) = terminal::size() {
                        outbox.control(&StreamControl::Resize(size));
                    }
                }
                signal = signals.next() => {
                    if !self.command || warned {
                        return Ok(End::Signal(signal));
                    }
                    // The command may want to clean up. A second signal does not wait for that.
                    warned = true;
                    outbox.control(&StreamControl::Signal(signal));
                }
            }
        }
    }
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
    quit: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    async fn next(&mut self) -> i32 {
        let kind = tokio::select! {
            _ = self.interrupt.recv() => SignalKind::interrupt(),
            _ = self.terminate.recv() => SignalKind::terminate(),
            _ = self.hangup.recv() => SignalKind::hangup(),
            _ = self.quit.recv() => SignalKind::quit(),
        };
        kind.as_raw_value()
    }
}

async fn receive(
    mut receiver: StreamReceiver,
    terminal: &mut Option<RawTerminal>,
) -> anyhow::Result<End> {
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    loop {
        let message = receiver.recv().await.map_err(ClientError::from)?;
        let Some((channel, data)) = message else {
            return Ok(End::Closed);
        };
        match channel {
            StreamChannel::Stdout => {
                if let Some(terminal) = terminal {
                    terminal.watch(&data);
                }
                let written = async {
                    stdout.write_all(&data).await?;
                    stdout.flush().await
                };
                output::written(written.await)?;
            }
            StreamChannel::Stderr => {
                stderr.write_all(&data).await?;
                stderr.flush().await?;
            }
            // Newer releases may say more, which is safe to miss.
            StreamChannel::Control => {
                if let Ok(StreamControl::Exited { code, signal }) = serde_json::from_slice(&data) {
                    return Ok(End::Exited(exit_code(code, signal)));
                }
            }
            StreamChannel::Stdin => {}
        }
    }
}

fn exit_code(code: Option<i32>, signal: Option<i32>) -> u8 {
    const UNKNOWN: u8 = 255;
    let code = code.or_else(|| signal.map(by_signal));
    code.and_then(|code| u8::try_from(code).ok())
        .unwrap_or(UNKNOWN)
}

pub fn by_signal(signal: i32) -> i32 {
    signal.saturating_add(128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_rules_of_a_shell() {
        assert_eq!(exit_code(Some(0), None), 0);
        assert_eq!(exit_code(Some(42), None), 42);
        assert_eq!(exit_code(None, Some(9)), 137);
        for (code, signal) in [(None, None), (Some(-1), None), (Some(3000), None)] {
            assert_eq!(exit_code(code, signal), 255);
        }
    }
}
