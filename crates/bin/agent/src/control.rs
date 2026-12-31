use std::{io, rc::Rc};

use roost_agent_proto::{AgentErrorCode, ApiKey, FromAgent, ToAgent};
use tokio::{net::UnixStream, select, sync::watch};

use crate::{
    activity,
    metadata::Metadata,
    renewal::Work,
    report,
    rules::Rules,
    system,
    wire::{Frames, agent_error, send},
};

pub async fn serve(
    stream: UnixStream,
    mut boot: watch::Receiver<bool>,
    metadata: Rc<Metadata>,
    key: watch::Sender<Option<ApiKey>>,
    rules: Rc<Rules>,
    answers: Work,
) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut frames = Frames::new(reader);
    send(&mut writer, &FromAgent::Hello(report::hello())).await?;
    let (mut greeted, mut announced) = (false, false);
    loop {
        let mut task = None;
        let answer = select! {
            booted = boot.wait_for(|booted| *booted), if greeted && !announced => {
                announced = true;
                if booted.is_err() {
                    continue;
                }
                FromAgent::Ready
            }
            frame = frames.next() => match frame? {
                Some(frame) => {
                    task = Some(answers.begin());
                    let request = frame.message();
                    if let Ok(ToAgent::Hello { api_key, .. }) = &request {
                        greeted = true;
                        key.send_replace(Some(api_key.clone()));
                    }
                    answer(request, &metadata, &rules).await
                }
                None => return Ok(()),
            },
        };
        send(&mut writer, &answer).await?;
        drop(task);
    }
}

async fn answer<E: std::fmt::Display>(
    request: Result<ToAgent, E>,
    metadata: &Metadata,
    rules: &Rules,
) -> FromAgent {
    let done = match request {
        Ok(ToAgent::Hello { .. }) => Ok(()),
        Ok(ToAgent::Report) => match rules.report() {
            Ok(()) => return FromAgent::Report(Box::new(report::gather().await)),
            Err(refused) => Err(refused),
        },
        Ok(ToAgent::Processes) => match rules.processes() {
            Ok(()) => match tokio::task::spawn_blocking(crate::processes::gather).await {
                Ok(Ok(snapshot)) => return FromAgent::Processes(snapshot),
                _ => Err(agent_error(
                    AgentErrorCode::Failed,
                    "could not read guest processes",
                )),
            },
            Err(refused) => Err(refused),
        },
        Ok(ToAgent::Shutdown { reboot }) => match rules.shutdown() {
            Ok(()) => system::shutdown(reboot).await,
            Err(refused) => Err(refused),
        },
        Ok(ToAgent::ShutdownIfUnused) => match rules.shutdown() {
            Ok(()) => match activity::nobody_needs_it(activity::gather().await) {
                Ok(()) => system::shutdown(false).await,
                Err(in_use) => Err(in_use),
            },
            Err(refused) => Err(refused),
        },
        Ok(ToAgent::Metadata(new)) => rules.ssh_keys().and_then(|()| metadata.apply(&new)),
        Ok(ToAgent::Unknown) => Err(agent_error(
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
    use roost_agent_proto::{FrameKind, GuestMetadata, encode, encode_message};
    use roost_types::{Incarnation, UnixMillis, VmId};
    use tokio::{
        io::AsyncWriteExt,
        net::unix::OwnedWriteHalf,
        task::{JoinHandle, LocalSet, spawn_local},
    };

    use super::*;
    use crate::rules::tests::rules;

    struct Host {
        frames: Frames,
        writer: OwnedWriteHalf,
        agent: JoinHandle<io::Result<()>>,
        boot: watch::Sender<bool>,
        key: watch::Receiver<Option<ApiKey>>,
    }

    impl Host {
        fn new() -> Self {
            Self::with(Rules::system())
        }

        fn with(rules: Rules) -> Self {
            let (host, agent) = UnixStream::pair().unwrap();
            let (boot, booted) = watch::channel(false);
            let (told, key) = watch::channel(None);
            let (reader, writer) = host.into_split();
            Self {
                frames: Frames::new(reader),
                writer,
                agent: spawn_local(serve(
                    agent,
                    booted,
                    Rc::new(Metadata::system()),
                    told,
                    Rc::new(rules),
                    Work::new(),
                )),
                boot,
                key,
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
    async fn requests_are_answered_in_order_and_readiness_is_announced_once() {
        LocalSet::new()
            .run_until(async {
                let mut host = Host::new();
                let FromAgent::Hello(hello) = host.next().await else {
                    panic!("the agent speaks first");
                };
                assert_eq!(hello.proto, roost_agent_proto::PROTO);
                assert_eq!(hello.boot_id.len(), 36);

                // The guest has booted, but the host has not said hello.
                host.boot.send_replace(true);
                let hello = ToAgent::Hello {
                    proto: 1,
                    incarnation: Incarnation::new(UnixMillis(1), [1; 10]),
                    api_key: ApiKey::new([7; ApiKey::LEN]),
                };
                assert_eq!(*host.key.borrow(), None);
                let done = host.ask(encode_message(&hello).unwrap()).await;
                assert_eq!(done, FromAgent::Done);
                assert_eq!(*host.key.borrow(), Some(ApiKey::new([7; ApiKey::LEN])));
                assert_eq!(host.next().await, FromAgent::Ready);

                let report = host.ask(encode_message(&ToAgent::Report).unwrap()).await;
                let FromAgent::Report(report) = report else {
                    panic!("{report:?}");
                };
                assert!(report.cpus > 0 && report.memory.0 > 0 && report.uptime_ms > 0);

                let snapshot = host.ask(encode_message(&ToAgent::Processes).unwrap()).await;
                let FromAgent::Processes(snapshot) = snapshot else {
                    panic!("{snapshot:?}");
                };
                assert!(snapshot.uptime_ms > 0);
                assert!(!snapshot.processes.is_empty());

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
    async fn what_the_guest_does_not_allow_is_refused() {
        let off = ["sshKeys", "shutdown", "report"].map(|part| format!("[{part}]\nenable=false\n"));
        let (_directory, rules) = rules(&off.concat());
        LocalSet::new()
            .run_until(async {
                let mut host = Host::with(rules);
                host.next().await;
                let metadata = GuestMetadata {
                    vm: VmId::new(UnixMillis(1), [1; 10]),
                    name: "web".parse().unwrap(),
                    hostname: None,
                    ssh_authorized_keys: Vec::new(),
                    user: None,
                };
                for request in [
                    ToAgent::Metadata(metadata),
                    ToAgent::Shutdown { reboot: false },
                    ToAgent::ShutdownIfUnused,
                    ToAgent::Report,
                    ToAgent::Processes,
                ] {
                    let answer = host.ask(encode_message(&request).unwrap()).await;
                    assert_eq!(code(answer), AgentErrorCode::Refused, "{request:?}");
                }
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
