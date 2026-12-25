use std::{
    future::pending,
    io,
    os::fd::{AsFd, OwnedFd},
    time::Duration,
};

use berth_agent_proto::{
    AgentErrorCode, FrameKind, StreamAnswer, StreamControl, StreamOpen, encode,
};
use berth_types::StreamChannel;
use berth_vmm_proto::{
    BackendError, CloseReason, ExecDecoder, MAX_AGENT_TEXT, MAX_EXEC_PAYLOAD, StreamKind, clean,
    encode_exec,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Notify,
    time::timeout,
};

use super::wire::{Frames, WireError, send};
use crate::sockets::{DialError, Offered, VsockPort, abandoned, drain};

const PIECE: usize = 16 << 10;
/// For the agent to say whether there will be a stream. Less than berthd waits for this process.
const OPEN_TIME: Duration = Duration::from_secs(5);
/// How long berthd may take to read the last output of a command.
const LAST_READ: Duration = Duration::from_secs(30);

/// Opens an exec or connect stream. The future carries its bytes once its client comes, and must run
/// until it ends.
pub async fn open(
    port: &VsockPort,
    kind: StreamKind,
    client: Offered,
) -> Result<impl Future<Output = CloseReason> + Send + 'static, BackendError> {
    let request = match kind {
        StreamKind::Exec(request) => StreamOpen::Exec(request),
        StreamKind::Connect { port } => StreamOpen::Connect { port },
        _ => return Err(BackendError::bug("not a stream of the agent")),
    };
    let guest = port.dial().await.map_err(|error| {
        BackendError::guest_unresponsive(match error {
            DialError::NoSidecar => "the vsock sidecar has ended",
            DialError::Busy => "the vsock sidecar takes no connection now",
            DialError::NoGuest => "the guest's agent does not answer",
        })
    })?;
    let answer = timeout(OPEN_TIME, begin(guest, request, client)).await;
    answer.unwrap_or_else(|_| Err(unresponsive(&WireError::Silent)))
}

fn unresponsive(error: &WireError) -> BackendError {
    BackendError::guest_unresponsive(error.to_string())
}

async fn begin(
    guest: UnixStream,
    request: StreamOpen,
    client: Offered,
) -> Result<impl Future<Output = CloseReason> + Send + 'static, BackendError> {
    let (reader, mut writer) = guest.into_split();
    let mut frames = Frames::new(reader);
    let sent = send(&mut writer, &request).await;
    sent.map_err(|error| unresponsive(&error))?;
    let answer = frames.next().await;
    let answer = answer.map_err(|error| unresponsive(&error))?;
    match answer.message() {
        Ok(StreamAnswer::Open) => {}
        Ok(StreamAnswer::Error(error)) => {
            let message = clean(&error.message, MAX_AGENT_TEXT);
            return Err(match error.code {
                AgentErrorCode::Unsupported => BackendError::refused(format!(
                    "the guest's agent is too old for this: {message}"
                )),
                _ => BackendError::refused(message),
            });
        }
        Ok(StreamAnswer::Unknown) => {
            let message = "the guest's agent gave an answer that this proxy does not know";
            return Err(BackendError::refused(message));
        }
        Err(error) => return Err(unresponsive(&WireError::Broken(error.to_string()))),
    }
    let guest = Guest { frames, writer };
    Ok(async move {
        let Some(host) = client.fetched().await else {
            return CloseReason::Requested;
        };
        let result = match request {
            StreamOpen::Exec(_) => exec(guest, host).await,
            _ => connect(guest, host).await,
        };
        result.err().unwrap_or(CloseReason::PeerClosed)
    })
}

struct Guest {
    frames: Frames<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

fn broken(what: &str) -> CloseReason {
    CloseReason::Protocol(what.to_owned())
}

fn guest_lost(error: WireError) -> CloseReason {
    match error {
        WireError::Closed => CloseReason::PeerClosed,
        WireError::Broken(what) => CloseReason::Protocol(what),
        WireError::Silent => CloseReason::Protocol(error.to_string()),
    }
}

/// For [`abandoned`], while the socket itself is in use.
fn state_of(host: &UnixStream) -> Result<OwnedFd, CloseReason> {
    let state = host.as_fd().try_clone_to_owned();
    state.map_err(|error| CloseReason::Io(error.to_string()))
}

/// berthd closed its end.
fn host_lost(_: io::Error) -> CloseReason {
    CloseReason::Requested
}

/// Ends with the command, or when berthd hangs up, which ends the command.
async fn exec(guest: Guest, host: UnixStream) -> Result<(), CloseReason> {
    let Guest { frames, writer } = guest;
    let host_state = state_of(&host)?;
    let (mut from_host, mut to_host) = host.into_split();
    tokio::select! {
        result = output(frames, &mut to_host) => result?,
        result = input(&mut from_host, writer) => result?,
        () = abandoned(&host_state, pending()) => return Err(CloseReason::Requested),
    }
    to_host.shutdown().await.map_err(host_lost)?;
    // Closing with something unread would cut off what berthd has not read yet.
    let _ = timeout(LAST_READ, drain(&mut from_host)).await;
    Ok(())
}

async fn output(
    mut frames: Frames<OwnedReadHalf>,
    host: &mut OwnedWriteHalf,
) -> Result<(), CloseReason> {
    loop {
        let frame = frames.next().await.map_err(guest_lost)?;
        let channel = match frame.kind {
            FrameKind::Stdout => StreamChannel::Stdout,
            FrameKind::Stderr => StreamChannel::Stderr,
            FrameKind::Stdin => return Err(broken("the guest sent input")),
            FrameKind::Json => {
                let control = match frame.message() {
                    Ok(control) => control,
                    Err(error) => return Err(broken(&error.to_string())),
                };
                let ended = match control {
                    StreamControl::Started { .. } => false,
                    StreamControl::Exited { .. } => true,
                    StreamControl::Unknown => continue,
                    _ => return Err(broken("the guest sent what only the host may say")),
                };
                write_exec(host, StreamChannel::Control, &json(&control)?).await?;
                if ended {
                    return Ok(());
                }
                continue;
            }
        };
        for payload in frame.payload.chunks(MAX_EXEC_PAYLOAD) {
            write_exec(host, channel, payload).await?;
        }
    }
}

async fn write_exec(
    host: &mut OwnedWriteHalf,
    channel: StreamChannel,
    payload: &[u8],
) -> Result<(), CloseReason> {
    let frame = encode_exec(channel as u8, payload).map_err(|error| broken(&error.to_string()))?;
    host.write_all(&frame).await.map_err(host_lost)
}

fn json(control: &StreamControl) -> Result<Vec<u8>, CloseReason> {
    serde_json::to_vec(control).map_err(|error| broken(&error.to_string()))
}

async fn input(host: &mut OwnedReadHalf, mut guest: OwnedWriteHalf) -> Result<(), CloseReason> {
    let mut decoder = ExecDecoder::default();
    let mut buffer = vec![0; PIECE];
    loop {
        while let Some(frame) = decoder.take().map_err(|error| broken(&error.to_string()))? {
            let frame = match StreamChannel::from_byte(frame.channel) {
                Some(StreamChannel::Stdin) => encode(FrameKind::Stdin, &frame.payload),
                Some(StreamChannel::Control) => match serde_json::from_slice(&frame.payload) {
                    Ok(
                        control @ (StreamControl::Resize(_)
                        | StreamControl::Signal(_)
                        | StreamControl::StdinEof),
                    ) => encode(FrameKind::Json, &json(&control)?),
                    Ok(StreamControl::Unknown) => continue,
                    _ => return Err(broken("berthd sent an unknown control message")),
                },
                _ => return Err(broken("berthd sent output")),
            };
            let frame = frame.map_err(|error| broken(&error.to_string()))?;
            guest
                .write_all(&frame)
                .await
                .map_err(|_| CloseReason::PeerClosed)?;
        }
        match host.read(&mut buffer).await.map_err(host_lost)? {
            0 => return Err(CloseReason::Requested),
            count => decoder.push(&buffer[..count]),
        }
    }
}

/// Each direction ends for itself.
async fn connect(guest: Guest, host: UnixStream) -> Result<(), CloseReason> {
    let Guest {
        mut frames,
        mut writer,
    } = guest;
    let host_state = state_of(&host)?;
    let input_ended = Notify::new();
    let (mut from_host, mut to_host) = host.into_split();
    let output = async {
        loop {
            let frame = frames.next().await.map_err(guest_lost)?;
            match frame.kind {
                FrameKind::Stdout => {
                    let written = to_host.write_all(&frame.payload).await;
                    written.map_err(host_lost)?;
                }
                FrameKind::Json => match frame.message() {
                    Ok(StreamControl::StdinEof) => {
                        return to_host.shutdown().await.map_err(host_lost);
                    }
                    Ok(StreamControl::Unknown) => {}
                    _ => return Err(broken("the guest sent something else than data")),
                },
                _ => return Err(broken("the guest sent something else than data")),
            }
        }
    };
    let input = async {
        let mut buffer = vec![0; PIECE];
        loop {
            let count = from_host.read(&mut buffer).await.map_err(host_lost)?;
            let frame = if count == 0 {
                encode(FrameKind::Json, &json(&StreamControl::StdinEof)?)
            } else {
                encode(FrameKind::Stdin, &buffer[..count])
            };
            let frame = frame.map_err(|error| broken(&error.to_string()))?;
            let written = writer.write_all(&frame).await;
            written.map_err(|_| CloseReason::PeerClosed)?;
            if count == 0 {
                input_ended.notify_one();
                return Ok(());
            }
        }
    };
    let both = async { tokio::try_join!(output, input).map(|_| ()) };
    tokio::select! {
        result = both => result,
        // The service in the guest may never notice that nobody listens.
        () = abandoned(&host_state, input_ended.notified()) => Err(CloseReason::Requested),
    }
}

#[cfg(test)]
mod tests {
    use berth_agent_proto::{AgentError, encode_message};
    use berth_types::{ExecRequest, PtySize};
    use proptest::{collection::vec, prelude::*, test_runner::TestRunner};

    use super::*;
    use crate::sockets::offer;

    fn hostile_bytes() -> impl Strategy<Value = Vec<u8>> {
        let error = AgentError {
            code: AgentErrorCode::Failed,
            message: "\u{1b}".repeat(5000),
        };
        let code = Some(3);
        let signal = None;
        let controls = [
            StreamControl::Started { pid: 7 },
            StreamControl::Exited { code, signal },
            StreamControl::StdinEof,
            StreamControl::Resize(PtySize { cols: 1, rows: 2 }),
        ];
        let answers = [StreamAnswer::Open, StreamAnswer::Error(error)];
        let data = vec![b'x'; MAX_EXEC_PAYLOAD + 1];
        let mut valid = controls.map(|it| encode_message(&it).unwrap()).to_vec();
        valid.extend(answers.map(|it| encode_message(&it).unwrap()));
        for kind in [FrameKind::Stdin, FrameKind::Stdout, FrameKind::Stderr] {
            valid.push(encode(kind, b"x").unwrap());
            valid.push(encode(kind, &data).unwrap());
        }
        let open = encode_message(&StreamAnswer::Open).unwrap();
        let change = (any::<prop::sample::Index>(), any::<u8>());
        let changed = (prop::sample::select(valid.clone()), vec(change, 0..3));
        let changed = changed.prop_map(|(mut frame, changes)| {
            for (index, byte) in changes {
                // Most of a long frame is data, where a change means nothing.
                let index = index.index(frame.len().min(64));
                frame[index] = byte;
            }
            frame
        });
        let part = prop_oneof![
            4 => prop::sample::select(valid),
            4 => changed,
            1 => vec(any::<u8>(), 0..64),
        ];
        (prop::bool::weighted(0.9), vec(part, 0..8)).prop_map(move |(opens, parts)| {
            let open = if opens { &open[..] } else { &[] };
            [open, &parts.concat()].concat()
        })
    }

    /// Whatever the guest sends, the stream ends, and berthd gets nothing that it cannot read.
    async fn attack(bytes: &[u8], request: StreamOpen) {
        let is_exec = matches!(request, StreamOpen::Exec(_));
        let (ours, mut guest) = UnixStream::pair().unwrap();
        let send = async move {
            // Fails once the proxy has hung up.
            let _ = guest.write_all(bytes).await;
            let _ = guest.shutdown().await;
            drain(&mut guest).await;
        };
        let serve = async {
            let (mut host, client) = UnixStream::pair().unwrap();
            let (offer, offered) = offer();
            offer.send(client).unwrap();
            let carry = match begin(ours, request, offered).await {
                Ok(carry) => carry,
                Err(error) => {
                    assert!(error.message.len() <= 2 * MAX_AGENT_TEXT);
                    assert!(!error.message.contains(char::is_control));
                    return;
                }
            };
            let read = async move {
                let mut output = Vec::new();
                host.read_to_end(&mut output).await.unwrap();
                output
            };
            let (_, output) = tokio::join!(carry, read);
            if is_exec {
                check(&output);
            }
        };
        let both = async { tokio::join!(send, serve) };
        let ended = timeout(Duration::from_secs(20), both).await;
        assert!(ended.is_ok(), "it does not end");
    }

    fn check(output: &[u8]) {
        let mut decoder = ExecDecoder::default();
        decoder.push(output);
        let mut length = 0;
        while let Some(frame) = decoder.take().unwrap() {
            length += encode_exec(frame.channel, &frame.payload).unwrap().len();
            match StreamChannel::from_byte(frame.channel).unwrap() {
                StreamChannel::Stdin => panic!("input for berthd"),
                StreamChannel::Stdout | StreamChannel::Stderr => {}
                StreamChannel::Control => assert!(matches!(
                    serde_json::from_slice(&frame.payload).unwrap(),
                    StreamControl::Started { .. } | StreamControl::Exited { .. }
                )),
            }
        }
        assert_eq!(length, output.len(), "a frame that was cut off");
    }

    #[test]
    fn no_bytes_break_a_stream() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let exec = StreamOpen::Exec(ExecRequest {
            argv: vec!["sh".into()],
            env: Default::default(),
            cwd: None,
            user: None,
            pty: None,
        });
        for request in [exec, StreamOpen::Connect { port: 22 }] {
            let result = TestRunner::default().run(&hostile_bytes(), |bytes| {
                runtime.block_on(attack(&bytes, request.clone()));
                Ok(())
            });
            result.unwrap();
        }
    }
}
