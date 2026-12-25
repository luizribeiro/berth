use std::io;

use berth_agent_proto::{AgentErrorCode, FromAgent, ToAgent};
use tokio::net::UnixStream;

use crate::{
    report,
    wire::{Frames, agent_error, send},
};

pub async fn serve(stream: UnixStream) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut frames = Frames::new(reader);
    send(&mut writer, &FromAgent::Hello(report::hello())).await?;
    while let Some(frame) = frames.next().await? {
        send(&mut writer, &answer(frame.message())).await?;
    }
    Ok(())
}

fn answer<E: std::fmt::Display>(request: Result<ToAgent, E>) -> FromAgent {
    let done = match request {
        Ok(ToAgent::Hello { .. }) => Ok(()),
        Ok(_) => Err(agent_error(
            AgentErrorCode::Unsupported,
            "this agent does not know the request",
        )),
        Err(error) => Err(agent_error(AgentErrorCode::Invalid, error.to_string())),
    };
    match done {
        Ok(()) => FromAgent::Done,
        Err(error) => FromAgent::Error(error),
    }
}

#[cfg(test)]
mod tests {
    use berth_agent_proto::{FrameKind, encode, encode_message};
    use berth_types::{Incarnation, UnixMillis};
    use tokio::{
        io::AsyncWriteExt,
        net::unix::OwnedWriteHalf,
        task::{JoinHandle, LocalSet, spawn_local},
    };

    use super::*;

    struct Host {
        frames: Frames,
        writer: OwnedWriteHalf,
        agent: JoinHandle<io::Result<()>>,
    }

    impl Host {
        fn new() -> Self {
            let (host, agent) = UnixStream::pair().unwrap();
            let (reader, writer) = host.into_split();
            Self {
                frames: Frames::new(reader),
                writer,
                agent: spawn_local(serve(agent)),
            }
        }

        async fn next(&mut self) -> FromAgent {
            self.frames
                .next()
                .await
                .unwrap()
                .unwrap()
                .message()
                .unwrap()
        }

        async fn ask(&mut self, bytes: Vec<u8>) -> FromAgent {
            self.writer.write_all(&bytes).await.unwrap();
            self.next().await
        }
    }

    fn code(answer: FromAgent) -> AgentErrorCode {
        match answer {
            FromAgent::Error(error) => error.code,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn requests_are_answered_in_order() {
        LocalSet::new()
            .run_until(async {
                let mut host = Host::new();
                let FromAgent::Hello(hello) = host.next().await else {
                    panic!("the agent speaks first");
                };
                assert_eq!(hello.proto, berth_agent_proto::PROTO);
                assert_eq!(hello.boot_id.len(), 36);

                let hello = ToAgent::Hello {
                    proto: 1,
                    incarnation: Incarnation::new(UnixMillis(1), [1; 10]),
                };
                let done = host.ask(encode_message(&hello).unwrap()).await;
                assert_eq!(done, FromAgent::Done);

                let newer = encode(FrameKind::Json, br#"{"t":"freeze","c":{"ms":5}}"#).unwrap();
                assert_eq!(code(host.ask(newer).await), AgentErrorCode::Unsupported);
                for bad in [
                    encode(FrameKind::Json, b"{").unwrap(),
                    encode(FrameKind::Stdin, b"{}").unwrap(),
                ] {
                    assert_eq!(code(host.ask(bad).await), AgentErrorCode::Invalid);
                }

                drop((host.writer, host.frames));
                host.agent.await.unwrap().unwrap();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_broken_frame_ends_the_connection() {
        LocalSet::new()
            .run_until(async {
                let mut host = Host::new();
                host.next().await;
                host.writer.write_all(&[0xff; 8]).await.unwrap();
                assert!(host.agent.await.unwrap().is_err());
            })
            .await;
    }
}
