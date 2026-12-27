use std::{io, rc::Rc, time::Duration};

use berth_agent_proto::{AgentError, AgentErrorCode, ExecRequest, StreamAnswer, StreamOpen};
use tokio::{
    net::{TcpStream, UnixStream},
    time::timeout,
};

use crate::{
    connect,
    exec::Process,
    rules::Rules,
    wire::{Frames, agent_error, send},
};

/// Who runs a command that names nobody.
const ROOT: &str = "root";
const OPEN_TIME: Duration = Duration::from_secs(10);
/// How long the host has to read the end of a stream. Closing earlier could cost it data that is
/// still on its way.
const CLOSE_TIME: Duration = Duration::from_secs(30);

pub async fn serve(stream: UnixStream, rules: Rc<Rules>) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut frames = Frames::new(reader);
    let Some(first) = timeout(OPEN_TIME, frames.next()).await?? else {
        return Ok(());
    };
    let error = match first.message() {
        Ok(StreamOpen::Exec(request)) => match start(request, &rules).await {
            Ok(process) => {
                send(&mut writer, &StreamAnswer::Open).await?;
                process.run(&mut frames, &mut writer).await?;
                return close(&mut frames).await;
            }
            Err(error) => error,
        },
        Ok(StreamOpen::Connect { port }) => match dial(port, &rules).await {
            Ok(service) => {
                send(&mut writer, &StreamAnswer::Open).await?;
                return connect::run(service, &mut frames, &mut writer).await;
            }
            Err(error) => error,
        },
        Ok(StreamOpen::Unknown) => agent_error(
            AgentErrorCode::Unsupported,
            "this agent does not know the kind of stream",
        ),
        Err(error) => agent_error(AgentErrorCode::Invalid, error.to_string()),
    };
    send(&mut writer, &StreamAnswer::Error(error)).await?;
    close(&mut frames).await
}

async fn start(request: ExecRequest, rules: &Rules) -> Result<Process, AgentError> {
    rules.exec(request.user.as_deref().unwrap_or(ROOT))?;
    Process::start(request).await
}

async fn dial(port: u16, rules: &Rules) -> Result<TcpStream, AgentError> {
    rules.connect(port)?;
    connect::dial(port).await
}

async fn close(frames: &mut Frames) -> io::Result<()> {
    let _ = timeout(CLOSE_TIME, frames.wait_for_close()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, net::Ipv4Addr};

    use berth_agent_proto::{ExecRequest, Frame, FrameKind, PtySize, StreamControl, encode};
    use rustix::process::{Pid, Signal, kill_process};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket, unix::OwnedWriteHalf},
        task::{JoinHandle, LocalSet, spawn_local},
        time::sleep,
    };

    use super::*;
    use crate::{rules::tests::rules, wire::CHUNK};

    const PATIENCE: Duration = Duration::from_secs(30);

    struct Host {
        frames: Frames,
        writer: OwnedWriteHalf,
        agent: JoinHandle<io::Result<()>>,
    }

    #[derive(Debug, Default)]
    struct Ended {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        code: Option<i32>,
        signal: Option<i32>,
    }

    impl Host {
        async fn open(open: &StreamOpen) -> (Self, StreamAnswer) {
            Self::open_by(open, Rules::system()).await
        }

        async fn open_by(open: &StreamOpen, rules: Rules) -> (Self, StreamAnswer) {
            let (host, agent) = UnixStream::pair().unwrap();
            let (reader, writer) = host.into_split();
            let mut host = Self {
                frames: Frames::new(reader),
                writer,
                agent: spawn_local(serve(agent, Rc::new(rules))),
            };
            send(&mut host.writer, open).await.unwrap();
            let answer = host.next().await.unwrap().message().unwrap();
            (host, answer)
        }

        async fn exec(request: ExecRequest) -> (Self, u32) {
            let (mut host, answer) = Self::open(&StreamOpen::Exec(request)).await;
            assert_eq!(answer, StreamAnswer::Open);
            match host.next().await.unwrap().message().unwrap() {
                StreamControl::Started { pid } => (host, pid),
                other => panic!("{other:?}"),
            }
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

        async fn end(mut self) -> Ended {
            let mut ended = Ended::default();
            loop {
                let frame = self.next().await.unwrap();
                match frame.kind {
                    FrameKind::Stdout => ended.stdout.extend(frame.payload),
                    FrameKind::Stderr => ended.stderr.extend(frame.payload),
                    FrameKind::Json => {
                        let StreamControl::Exited { code, signal } = frame.message().unwrap()
                        else {
                            panic!("{frame:?}");
                        };
                        (ended.code, ended.signal) = (code, signal);
                        drop((self.frames, self.writer));
                        self.agent.await.unwrap().unwrap();
                        return ended;
                    }
                    FrameKind::Stdin => panic!("{frame:?}"),
                }
            }
        }

        /// Reads until the output contains `text`.
        async fn read_until(&mut self, text: &str) -> String {
            let mut seen = String::new();
            while !seen.contains(text) {
                let frame = self.next().await.unwrap();
                assert_eq!(frame.kind, FrameKind::Stdout, "{frame:?} after {seen}");
                seen += &String::from_utf8(frame.payload).unwrap();
            }
            seen
        }
    }

    fn sh(script: &str) -> ExecRequest {
        ExecRequest {
            argv: ["sh", "-c", script].map(Into::into).into(),
            // The build sandbox has a shell only where its own PATH says.
            env: BTreeMap::from([("PATH".into(), std::env::var("PATH").unwrap())]),
            cwd: None,
            user: None,
            pty: None,
        }
    }

    fn with_terminal(script: &str) -> ExecRequest {
        ExecRequest {
            pty: Some(PtySize { cols: 80, rows: 24 }),
            ..sh(script)
        }
    }

    async fn run(request: ExecRequest) -> Ended {
        Host::exec(request).await.0.end().await
    }

    fn error(answer: StreamAnswer) -> AgentErrorCode {
        match answer {
            StreamAnswer::Error(error) => error.code,
            other => panic!("{other:?}"),
        }
    }

    fn is_running(pid: u32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // One that nobody has asked how it ended still has its number.
        stat.rsplit_once(") ")
            .is_some_and(|(_, state)| !state.starts_with('Z'))
    }

    async fn wait_until_gone(pid: u32) {
        let gone = async {
            while is_running(pid) {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(PATIENCE, gone).await.unwrap();
    }

    /// Ends a process that a command left behind.
    fn kill(pid: u32) {
        let pid = Pid::from_raw(pid.try_into().unwrap()).unwrap();
        kill_process(pid, Signal::KILL).unwrap();
    }

    async fn local<F: Future>(test: F) -> F::Output {
        LocalSet::new().run_until(test).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn both_outputs_and_the_way_it_ended_are_reported() {
        local(async {
            let ended = run(sh("echo out; echo err >&2; exit 7")).await;
            assert_eq!(ended.stdout, b"out\n");
            assert_eq!(ended.stderr, b"err\n");
            assert_eq!((ended.code, ended.signal), (Some(7), None));

            let ended = run(sh("kill -TERM $$")).await;
            assert_eq!((ended.code, ended.signal), (None, Some(15)));
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_and_directory_are_the_requested_ones() {
        local(async {
            let mut request = sh("pwd; echo \"$GREETING\"; env");
            request.cwd = Some("/proc".into());
            request.env.insert("GREETING".into(), "hi there".into());
            let output = String::from_utf8(run(request).await.stdout).unwrap();
            assert!(output.starts_with("/proc\nhi there\n"), "{output}");
            for name in ["HOME", "USER", "LOGNAME", "SHELL"] {
                assert!(output.contains(&format!("\n{name}=")), "{name}: {output}");
            }
            assert!(!output.contains("CARGO"), "{output}");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn what_cannot_start_says_why() {
        local(async {
            let request = |argv: &[&str]| ExecRequest {
                argv: argv.iter().map(ToString::to_string).collect(),
                ..sh("")
            };
            let mut stranger = sh("true");
            stranger.user = Some("no-such-user".into());
            let mut nowhere = sh("true");
            nowhere.cwd = Some("/no/such/directory".into());
            for (request, code) in [
                (request(&[]), AgentErrorCode::Invalid),
                (request(&["a\0b"]), AgentErrorCode::Invalid),
                (request(&["no-such-command"]), AgentErrorCode::NotFound),
                (
                    request(&["/proc/version"]),
                    AgentErrorCode::PermissionDenied,
                ),
                (stranger, AgentErrorCode::NotFound),
                (nowhere, AgentErrorCode::NotFound),
            ] {
                let (host, answer) = Host::open(&StreamOpen::Exec(request)).await;
                assert_eq!(error(answer), code);
                drop((host.frames, host.writer));
                host.agent.await.unwrap().unwrap();
            }
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn input_reaches_the_command_until_its_end() {
        local(async {
            let (mut host, _) = Host::exec(sh("cat; echo done")).await;
            host.stdin(b"one\n").await;
            assert_eq!(host.read_until("one\n").await, "one\n");
            host.stdin(b"two\n").await;
            host.control(StreamControl::StdinEof).await;
            assert_eq!(host.end().await.stdout, b"two\ndone\n");
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn large_output_arrives_whole_at_a_slow_host() {
        local(async {
            let (host, _) = Host::exec(sh("head -c 10485760 /dev/zero | tr '\\0' x")).await;
            sleep(Duration::from_millis(300)).await;
            let ended = host.end().await;
            assert_eq!(ended.stdout.len(), 10 << 20);
            assert!(ended.stdout.iter().all(|byte| *byte == b'x'));
            assert_eq!(ended.code, Some(0));
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_process_left_behind_does_not_hold_the_stream_open() {
        local(async {
            // All of them end some time, also if this test fails.
            for left in [
                "sleep 60",
                "for i in $(seq 1200); do echo x; sleep 0.05; done",
                "ulimit -t 10; while :; do echo x; done",
            ] {
                let script = format!(
                    "trap '' HUP PIPE; ({left}) & echo $! >&2; head -c 10000 /dev/zero | tr '\\0' o; \
                     exit 5"
                );
                let ended = run(sh(&script)).await;
                let pid = String::from_utf8(ended.stderr).unwrap();
                // The one that writes without a pause also complains when nobody reads any more.
                let pid = pid.lines().next().unwrap().parse().unwrap();
                assert!(is_running(pid), "{left}");
                kill(pid);
                assert_eq!(ended.code, Some(5), "{left}");
                let own = ended.stdout.iter().filter(|byte| **byte == b'o');
                assert_eq!(own.count(), 10_000, "{left}");

                let script = format!("trap '' HUP PIPE; ({left}) & echo pid $!.; exit 5");
                let ended = run(with_terminal(&script)).await;
                let output = String::from_utf8(ended.stdout).unwrap();
                let (_, pid) = output.split_once("pid ").unwrap();
                let pid = pid.split_once('.').unwrap().0.parse().unwrap();
                assert!(is_running(pid), "{left}");
                kill(pid);
                assert_eq!(ended.code, Some(5), "{left}");
            }
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_has_a_size_that_follows_the_host() {
        local(async {
            let script = "test -t 0 && test -t 2 && stty size; trap 'stty size; exit 3' WINCH; \
                          echo ready; while :; do sleep 0.05; done";
            let (mut host, _) = Host::exec(with_terminal(script)).await;
            assert!(host.read_until("ready").await.starts_with("24 80"));
            let size = PtySize {
                cols: 132,
                rows: 50,
            };
            host.control(StreamControl::Resize(size)).await;
            host.read_until("50 132").await;
            assert_eq!(host.end().await.code, Some(3));
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_end_of_input_reaches_a_terminal_also_within_a_line() {
        local(async {
            for input in [&b"whole line\n"[..], b"part of a line", b""] {
                let (mut host, _) = Host::exec(with_terminal("cat; exit 4")).await;
                host.stdin(input).await;
                host.control(StreamControl::StdinEof).await;
                assert_eq!(host.end().await.code, Some(4), "{input:?}");
            }
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn control_c_in_a_terminal_and_signals_interrupt_the_command() {
        local(async {
            // Whoever runs this test in the background of a script lets it ignore the interrupt.
            let script = "exec env --default-signal=INT sh -c 'echo ready; exec sleep 600'";
            let (mut host, _) = Host::exec(with_terminal(script)).await;
            host.read_until("ready").await;
            host.stdin(&[3]).await;
            assert_eq!(host.end().await.signal, Some(2));

            let (mut host, _) = Host::exec(sh("echo ready; sleep 600")).await;
            host.read_until("ready").await;
            host.control(StreamControl::Signal(15)).await;
            assert_eq!(host.end().await.signal, Some(15));
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_host_that_hangs_up_takes_the_command_with_it() {
        /// Hangs up on a command that has said `ready` and its own number or that of a child.
        async fn hang_up_on(script: String) {
            let (mut host, _) = Host::exec(sh(&script)).await;
            let ready = host.read_until("ready\n").await;
            let pid = ready.split(' ').next().unwrap().parse().unwrap();
            drop((host.frames, host.writer));
            assert!(host.agent.await.unwrap().is_err());
            wait_until_gone(pid).await;
        }
        async fn hang_up_on_one_that_reads_nothing() {
            let (mut host, pid) = Host::exec(sh("exec sleep 600")).await;
            let flood = async {
                loop {
                    host.stdin(&[0; CHUNK]).await;
                }
            };
            assert!(timeout(Duration::from_secs(1), flood).await.is_err());
            drop((host.frames, host.writer));
            assert!(host.agent.await.unwrap().is_err());
            wait_until_gone(pid).await;
        }
        async fn hang_up_on_one_that_says_goodbye() {
            let directory = tempfile::tempdir().unwrap();
            let goodbye = directory.path().join("goodbye");
            hang_up_on(format!(
                "trap 'sleep 0.5; echo > {}; exit' HUP; echo $$ ready; \
                 for i in $(seq 600); do sleep 0.1; done",
                goodbye.display()
            ))
            .await;
            assert!(goodbye.exists());
        }
        let deaf = "trap '' HUP; for i in $(seq 600); do sleep 0.1; done";
        local(async {
            tokio::join!(
                hang_up_on("echo $$ ready; sleep 600".into()),
                hang_up_on(format!("echo $$ ready; {deaf}")),
                // The command itself ends, but not its child.
                hang_up_on(format!("({deaf}) & echo $! ready; wait")),
                hang_up_on_one_that_reads_nothing(),
                hang_up_on_one_that_says_goodbye(),
            )
        })
        .await;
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
    async fn the_guest_decides_who_runs_commands_and_which_ports_are_open() {
        local(async {
            let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = service.local_addr().unwrap().port();
            let connect = StreamOpen::Connect { port };
            for (text, open) in [
                ("[exec]\nusers = ['deploy']", StreamOpen::Exec(sh("true"))),
                ("[connect]\nports = [1]", connect.clone()),
            ] {
                let (_directory, rules) = rules(text);
                let (_, answer) = Host::open_by(&open, rules).await;
                assert_eq!(error(answer), AgentErrorCode::Refused);
            }
            let (_directory, rules) = rules(&format!("[connect]\nports = [{port}]"));
            let (_, answer) = Host::open_by(&connect, rules).await;
            assert_eq!(answer, StreamAnswer::Open);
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
                (br#"{"t":"exec"}"#, AgentErrorCode::Invalid),
            ] {
                let (host, agent) = UnixStream::pair().unwrap();
                let agent = spawn_local(serve(agent, Rc::new(Rules::system())));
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
