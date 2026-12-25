use std::{io, time::Duration};

use berth_agent_proto::{AgentErrorCode, StreamAnswer, StreamOpen};
use tokio::{net::UnixStream, time::timeout};

use crate::{
    connect,
    wire::{Frames, agent_error, send},
};

const OPEN_TIME: Duration = Duration::from_secs(10);
/// How long the host has to read the end of a stream. Closing earlier could cost it data that is
/// still on its way.
const CLOSE_TIME: Duration = Duration::from_secs(30);

pub async fn serve(stream: UnixStream) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut frames = Frames::new(reader);
    let Some(first) = timeout(OPEN_TIME, frames.next()).await?? else {
        return Ok(());
    };
    let error = match first.message() {
        Ok(StreamOpen::Connect { port }) => match connect::dial(port).await {
            Ok(service) => {
                send(&mut writer, &StreamAnswer::Open).await?;
                return connect::run(service, &mut frames, &mut writer).await;
            }
            Err(error) => error,
        },
        Ok(_) => agent_error(
            AgentErrorCode::Unsupported,
            "this agent does not know the kind of stream",
        ),
        Err(error) => agent_error(AgentErrorCode::Invalid, error.to_string()),
    };
    send(&mut writer, &StreamAnswer::Error(error)).await?;
    close(&mut frames).await
}

async fn close(frames: &mut Frames) -> io::Result<()> {
    let _ = timeout(CLOSE_TIME, frames.wait_for_close()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use berth_agent_proto::{Frame, FrameKind, StreamControl, encode};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket, unix::OwnedWriteHalf},
        task::{JoinHandle, LocalSet, spawn_local},
    };

    use super::*;
    use crate::wire::CHUNK;

    const PATIENCE: Duration = Duration::from_secs(30);

    struct Host {
        frames: Frames,
        writer: OwnedWriteHalf,
        agent: JoinHandle<io::Result<()>>,
    }

    impl Host {
        async fn open(open: &StreamOpen) -> (Self, StreamAnswer) {
            let (host, agent) = UnixStream::pair().unwrap();
            let (reader, writer) = host.into_split();
            let mut host = Self {
                frames: Frames::new(reader),
                writer,
                agent: spawn_local(serve(agent)),
            };
            send(&mut host.writer, open).await.unwrap();
            let answer = host.next().await.unwrap().message().unwrap();
            (host, answer)
        }

        async fn next(&mut self) -> Option<Frame> {
            timeout(PATIENCE, self.frames.next())
                .await
                .unwrap()
                .unwrap()
        }

        async fn control(&mut self, control: StreamControl) {
            send(&mut self.writer, &control).await.unwrap();
        }

        async fn stdin(&mut self, data: &[u8]) {
            for part in data.chunks(CHUNK) {
                let frame = encode(FrameKind::Stdin, part).unwrap();
                self.writer.write_all(&frame).await.unwrap();
            }
        }
    }

    fn error(answer: StreamAnswer) -> AgentErrorCode {
        match answer {
            StreamAnswer::Error(error) => error.code,
            other => panic!("{other:?}"),
        }
    }

    async fn local<F: Future>(test: F) -> F::Output {
        LocalSet::new().run_until(test).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_port_is_carried_in_both_directions_with_its_ends() {
        local(async {
            let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = service.local_addr().unwrap().port();
            let served = spawn_local(async move {
                let (mut client, _) = service.accept().await.unwrap();
                let mut request = Vec::new();
                client.read_to_end(&mut request).await.unwrap();
                client.write_all(&request).await.unwrap();
            });
            let (mut host, answer) = Host::open(&StreamOpen::Connect { port }).await;
            assert_eq!(answer, StreamAnswer::Open);
            let sent = vec![7; 300_000];
            host.stdin(&sent).await;
            host.control(StreamControl::StdinEof).await;
            let mut received = Vec::new();
            loop {
                let frame = host.next().await.unwrap();
                if frame.kind == FrameKind::Json {
                    assert_eq!(frame.message(), Ok(StreamControl::StdinEof));
                    break;
                }
                assert_eq!(frame.kind, FrameKind::Stdout);
                received.extend(frame.payload);
            }
            assert!(received == sent);
            served.await.unwrap();
            drop((host.frames, host.writer));
            host.agent.await.unwrap().unwrap();

            // Held, so that nobody else gets the port, but nobody listens.
            let held = TcpSocket::new_v4().unwrap();
            held.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let port = held.local_addr().unwrap().port();
            let (_host, answer) = Host::open(&StreamOpen::Connect { port }).await;
            assert_eq!(error(answer), AgentErrorCode::ConnectionRefused);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_host_that_hangs_up_ends_the_connection_to_a_service_that_reads_nothing() {
        local(async {
            let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = service.local_addr().unwrap().port();
            let (mut host, answer) = Host::open(&StreamOpen::Connect { port }).await;
            assert_eq!(answer, StreamAnswer::Open);
            let (_client, _) = service.accept().await.unwrap();
            let flood = async {
                loop {
                    host.stdin(&[0; CHUNK]).await;
                }
            };
            assert!(timeout(Duration::from_secs(2), flood).await.is_err());
            drop((host.frames, host.writer));
            timeout(PATIENCE, host.agent)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_and_broken_openings_are_refused() {
        local(async {
            for (opening, code) in [
                (
                    &br#"{"t":"file","c":{"path":"/"}}"#[..],
                    AgentErrorCode::Unsupported,
                ),
                (br#"{"t":"connect"}"#, AgentErrorCode::Invalid),
            ] {
                let (host, agent) = UnixStream::pair().unwrap();
                let agent = spawn_local(serve(agent));
                let (reader, mut writer) = host.into_split();
                let mut frames = Frames::new(reader);
                let opening = encode(FrameKind::Json, opening).unwrap();
                writer.write_all(&opening).await.unwrap();
                let answer = frames.next().await.unwrap().unwrap().message().unwrap();
                assert_eq!(error(answer), code);
                drop((frames, writer));
                agent.await.unwrap().unwrap();
            }
        })
        .await;
    }
}
