//! Commands that talk to a guest. Only the ones without a terminal; those are in `terminal`.

use std::{
    fs,
    future::pending,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use roost_api::{ProblemCode, StreamChannel};
use roost_types::{Incarnation, StreamControl, UnixMillis};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

use crate::{
    replies::{VM, everything, vm},
    server::{Answer, Node, ok, problem, stream},
};

fn control(message: &StreamControl) -> bytes::Bytes {
    serde_json::to_vec(message).unwrap().into()
}

fn is(data: &[u8], message: &StreamControl) -> bool {
    serde_json::from_slice::<StreamControl>(data).unwrap() == *message
}

/// Answers the first requests with `early`, and the ones after them with `then`.
fn at_last(
    times: usize,
    early: impl Fn() -> Answer + Send + Sync + 'static,
    then: impl Fn() -> Answer + Send + Sync + 'static,
) -> Node {
    let seen = AtomicUsize::new(0);
    Node::start(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) < times {
            early()
        } else {
            then()
        }
    })
}

fn just_started() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = UnixMillis(now.as_millis().try_into().unwrap());
    Incarnation::new(now, [0; 10]).to_string()
}

/// Says on both outputs what it got as input, and ends with `code` when there is no more.
fn shout(code: i32) -> Answer {
    stream(async move |mut stream| {
        while let Some((channel, data)) = stream.recv().await.unwrap() {
            match channel {
                StreamChannel::Stdin => {
                    let loud = data.to_ascii_uppercase().into();
                    stream.send(StreamChannel::Stdout, loud).await.unwrap();
                    stream.send(StreamChannel::Stderr, data).await.unwrap();
                }
                StreamChannel::Control if is(&data, &StreamControl::StdinEof) => break,
                _ => {}
            }
        }
        // Something that only a newer release says must not matter.
        let news = br#"{"t":"weather","c":{"rain":true}}"#;
        let news = news.as_slice().into();
        stream.send(StreamChannel::Control, news).await.unwrap();
        let exited = StreamControl::Exited {
            code: Some(code),
            signal: None,
        };
        let exited = control(&exited);
        stream.send(StreamChannel::Control, exited).await.unwrap();
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_passes_input_both_outputs_and_the_exit_code() {
    let node = Node::start(|_| shout(42));
    let args = ["vm", "exec", "web", "--env", "A=b", "--", "tr", "-d", "x"];
    let output = node.roost_with(&args, b"hello\n").await;
    assert_eq!(output.stdout, b"HELLO\n");
    assert_eq!(output.stderr, b"hello\n");
    assert_eq!(output.status.code(), Some(42));
    let seen = node.last("vm.exec");
    let request: serde_json::Value = serde_json::from_str(seen.query("request").unwrap()).unwrap();
    assert_eq!(request["argv"], json!(["tr", "-d", "x"]));
    assert_eq!(request["env"], json!({ "A": "b" }));
    assert_eq!(request["pty"], json!(null));
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_waits_for_a_guest_that_is_starting() {
    let starting = || problem(ProblemCode::GuestStarting);
    let node = at_last(2, starting, || shout(0));
    let args = ["vm", "exec", "web", "--", "cat"];
    let output = node.roost_with(&args, b"hello").await;
    assert_eq!(output.stdout, b"HELLO");
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(said.matches("still starting").count(), 1, "{said}");
    assert_eq!(node.seen().len(), 3);

    let node = Node::start(move |_| starting());
    node.fails(&["vm", "exec", "web", "--no-wait", "true"], 1)
        .await;
    assert_eq!(node.seen().len(), 1);
    let begun = Instant::now();
    node.fails(&["--timeout", "2s", "vm", "exec", "web", "true"], 1)
        .await;
    assert!(begun.elapsed() < Duration::from_secs(20));

    // What ends otherwise is not worth another try.
    let node = Node::start(|_| problem(ProblemCode::AgentUnavailable));
    node.fails(&["vm", "exec", "web", "true"], 1).await;
    assert_eq!(node.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_is_not_in_the_guest_ends_as_in_a_shell() {
    for (code, status) in [
        (ProblemCode::GuestNotFound, 127),
        (ProblemCode::GuestNotAllowed, 126),
    ] {
        let node = Node::start(move |_| problem(code));
        let error = node.fails(&["vm", "exec", "web", "true"], status).await;
        assert!(error.contains("because the test says so"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_was_lost_has_an_unknown_outcome() {
    let node = Node::start(|_| stream(async |stream| drop(stream.close().await)));
    let error = node.fails(&["vm", "exec", "web", "true"], 5).await;
    assert!(error.contains("before the command"), "{error}");
    // The daemon ended, so nobody said goodbye.
    let node = Node::start(|_| stream(async |stream| drop(stream)));
    let error = node.fails(&["vm", "exec", "web", "true"], 5).await;
    assert!(error.contains("may still run"), "{error}");
    let node = Node::start(|_| problem(ProblemCode::NotFound));
    node.fails(&["vm", "exec", "web", "true"], 4).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_console_takes_every_byte_of_a_script() {
    let node = Node::start(|_| {
        stream(async |mut stream| {
            let mut got = Vec::new();
            while !got.ends_with(b"end") {
                let (channel, data) = stream.recv().await.unwrap().unwrap();
                assert_eq!(channel, StreamChannel::Stdin);
                got.extend_from_slice(&data);
            }
            let echo = got.into();
            stream.send(StreamChannel::Stdout, echo).await.unwrap();
            stream.close().await.unwrap();
        })
    });
    let args = ["vm", "console", "web", "--replay", "100"];
    let output = node.roost_with(&args, b"\x1d.\x03end").await;
    assert_eq!(output.stdout, b"\x1d.\x03end");
    assert!(output.status.success());
    assert_eq!(node.last("vm.console").query("replayBytes"), Some("100"));
}

/// The guest talks after the client has no more to say, as a web server does.
fn half_close() -> Answer {
    stream(async |mut stream| {
        let mut got = Vec::new();
        loop {
            match stream.recv().await.unwrap() {
                Some((StreamChannel::Stdin, data)) => got.extend_from_slice(&data),
                Some((_, data)) if is(&data, &StreamControl::StdinEof) => break,
                other => panic!("{other:?}"),
            }
        }
        got.reverse();
        stream
            .send(StreamChannel::Stdout, got.into())
            .await
            .unwrap();
        let done = control(&StreamControl::StdinEof);
        stream.send(StreamChannel::Control, done).await.unwrap();
        // Hangs up only after the client has.
        while let Ok(Some(_)) = stream.recv().await {}
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_listens_for_a_vm_that_cannot_be_reached() {
    let with = |phase: &'static str, state: &'static str| {
        Node::start(move |_| {
            let mut vm = vm();
            vm["status"]["phase"] = phase.into();
            vm["status"]["agent"]["state"] = state.into();
            // From 2023.
            vm["status"]["incarnation"] = VM.into();
            ok(&vm)
        })
    };
    let node = with("stopped", "absent");
    let error = node.fails(&["vm", "connect", "web", "22"], 1).await;
    assert!(error.contains("web is stopped"), "{error}");
    let node = with("running", "absent");
    let error = node.fails(&["vm", "connect", "web", "80"], 1).await;
    assert!(
        error.contains("no guest agent has answered in web"),
        "{error}"
    );
    let node = Node::start(|_| problem(ProblemCode::NotFound));
    node.fails(&["vm", "connect", "web", "80"], 4).await;

    // Port 22 is forwarded, and an agent that is lost may come back.
    for (state, port, warns) in [("absent", "22", false), ("lost", "80", true)] {
        let node = with("running", state);
        let mut child = (node.command(&["vm", "connect", "web", port]))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = lines.next_line().await.unwrap().unwrap();
        assert!(first.starts_with("127.0.0.1:"), "{first}");
        child.kill().await.unwrap();
        let mut said = String::new();
        let mut stderr = child.stderr.take().unwrap();
        stderr.read_to_string(&mut said).await.unwrap();
        assert_eq!(said.contains("does not answer now"), warns, "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_can_end_in_one_direction_first() {
    let tried = AtomicUsize::new(0);
    let node = Node::start(move |seen| match seen.op.id {
        "vm.get" => ok(&vm()),
        // Whoever connects while the guest is starting gets through later.
        _ if tried.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) => {
            problem(ProblemCode::GuestStarting)
        }
        _ => half_close(),
    });
    let args = ["vm", "connect", "--stdio", "web", "80"];
    let output = node.roost_with(&args, b"abc").await;
    assert_eq!(output.stdout, b"cba");
    assert!(output.status.success());
    assert_eq!(node.last("vm.connect").query("port"), Some("80"));

    let mut child = (node.command(&["-o", "json", "vm", "connect", "web", "80"]))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next_line().await.unwrap().unwrap();
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    let address = first["listen"].as_str().unwrap();
    assert!(address.starts_with("127.0.0.1:"), "{address}");
    for text in ["one", "two"] {
        let mut connection = TcpStream::connect(address).await.unwrap();
        connection.write_all(text.as_bytes()).await.unwrap();
        connection.shutdown().await.unwrap();
        let mut reply = String::new();
        connection.read_to_string(&mut reply).await.unwrap();
        assert_eq!(reply, text.chars().rev().collect::<String>());
    }
    child.kill().await.unwrap();
}

/// A port of the host that leads to the guest takes a connection although nobody listens there.
#[tokio::test(flavor = "multi_thread")]
async fn ssh_waits_until_its_server_speaks() {
    let greets = || {
        stream(async |mut stream| {
            let hello = b"SSH-2.0-test\n".as_slice().into();
            stream.send(StreamChannel::Stdout, hello).await.unwrap();
            stream.close().await.unwrap();
        })
    };
    let hangs_up = || stream(async |stream| drop(stream.close().await));
    let args = ["vm", "connect", "--stdio", "--greeted", "web", "22"];
    for early in [hangs_up as fn() -> Answer, || {
        problem(ProblemCode::GuestStarting)
    }] {
        let node = at_last(1, early, greets);
        let output = node.roost(&args).await;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"SSH-2.0-test\n");
        assert_eq!(node.seen().len(), 2);
    }
    let hurried = ["--timeout", "1s"].iter().chain(&args).copied();
    let hurried: Vec<_> = hurried.collect();
    let node = Node::start(move |_| hangs_up());
    let error = node.fails(&hurried, 1).await;
    assert!(error.contains("nobody in the guest answers"), "{error}");
    let begun = Instant::now();
    let node = Node::start(|_| stream(async |_open| pending().await));
    node.fails(&hurried, 1).await;
    assert!(begun.elapsed() < Duration::from_secs(8));
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_does_not_wait_for_a_server_that_a_ready_guest_does_not_have() {
    let guest = |states: &'static [&'static str]| {
        let refused = AtomicUsize::new(0);
        Node::start(move |seen| {
            if seen.op.id == "vm.get" {
                let mut vm = vm();
                let state = states[refused.load(Ordering::SeqCst) - 1];
                vm["status"]["agent"]["state"] = state.into();
                return ok(&vm);
            }
            refused.fetch_add(1, Ordering::SeqCst);
            problem(ProblemCode::GuestRefused)
        })
    };
    let args = ["vm", "connect", "--stdio", "--greeted", "web", "22"];
    // It may have come up between the refusal and the look at the guest.
    for (states, tries) in [(&["ready"][..], 2), (&["connected", "ready"], 3)] {
        let node = guest(states);
        node.fails(&args, 1).await;
        let seen = node.seen();
        let tried = seen.iter().filter(|seen| seen.op.id == "vm.connect");
        assert_eq!(tried.count(), tries);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_console_ends_like_any_interrupted_program() {
    let node = Node::start(|_| {
        stream(async |mut stream| {
            let hello = b"hello\n".as_slice().into();
            stream.send(StreamChannel::Stdout, hello).await.unwrap();
            while let Ok(Some(_)) = stream.recv().await {}
        })
    });
    let mut child = (node.command(&["vm", "console", "web"]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut hello = [0; 6];
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut hello).await.unwrap();
    let pid = child.id().and_then(|id| Pid::from_raw(id.cast_signed()));
    kill_process(pid.unwrap(), Signal::TERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait());
    assert_eq!(status.await.unwrap().unwrap().code(), Some(143));
}

/// shows vm.ssh on any
#[tokio::test(flavor = "multi_thread")]
async fn ssh_reaches_the_guest_through_its_proxy_command() {
    let node = Node::start(|seen| match seen.op.id {
        "vm.connect" => stream(async |mut stream| {
            let hello = b"SSH-2.0-test\n".as_slice().into();
            stream.send(StreamChannel::Stdout, hello).await.unwrap();
            stream.close().await.unwrap();
        }),
        _ => everything(seen),
    });
    fs::create_dir(node.path("bin")).unwrap();
    let script = r#"#!/bin/sh
for word do
    case $word in ProxyCommand=*) exec /bin/sh -c "${word#*=}" ;; esac
done
exit 1
"#;
    let ssh = node.write("bin/ssh", script);
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(node.ok(&["vm", "ssh", "web"]).await, "SSH-2.0-test\n");
    node.last("vm.connect");
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_gets_a_proxy_command_and_host_keys_of_this_vm() {
    let node = Node::start(everything);
    fs::create_dir(node.path("bin")).unwrap();
    let ssh = node.write("bin/ssh", "#!/bin/sh\nprintf '%s\\n' \"$@\"\nexit 7\n");
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let args = ["vm", "ssh", "web", "--ssh-arg=-A", "uptime", "-p"];
    let output = node.roost(&args).await;
    assert_eq!(output.status.code(), Some(7));
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    let roost = env!("CARGO_BIN_EXE_roost");
    let proxy = format!("ProxyCommand={roost} --instance roost-test vm connect --stdio {VM} 22");
    assert!(lines.contains(&&*proxy), "{text}");
    let hosts = node.path("state/roost/known_hosts").join(VM);
    let hosts = format!("UserKnownHostsFile=\"{}\"", hosts.display());
    assert!(lines.contains(&&*hosts), "{text}");
    // Otherwise ssh may hide what the proxy command says.
    assert!(lines.contains(&"ControlPersist=no"), "{text}");
    assert!(
        lines.ends_with(&["-l", "ana", "-A", "--", VM, "uptime", "-p"]),
        "{text}"
    );

    // Nobody was created with this VM, so its agent says who has the keys.
    let without = |states: &'static [(&'static str, Option<&'static str>)]| {
        let asked = AtomicUsize::new(0);
        let node = Node::start(move |seen| {
            let mut vm = vm();
            vm["spec"]["cloudInit"] = json!({});
            vm["status"]["incarnation"] = just_started().into();
            if seen.op.id == "vm.get" {
                let state = states.get(asked.fetch_add(1, Ordering::SeqCst));
                let (state, user) = state.or(states.last()).unwrap();
                vm["status"]["agent"]["state"] = (*state).into();
                vm["status"]["agent"]["user"] = json!(user);
                ok(&vm)
            } else {
                everything(seen)
            }
        });
        fs::create_dir(node.path("bin")).unwrap();
        fs::copy(&ssh, node.path("bin/ssh")).unwrap();
        node
    };
    let root = &["-l", "root", "--", VM][..];
    let debian = &["-l", "debian", "--", VM][..];
    const READY: (&str, Option<&str>) = ("ready", Some("debian"));
    for (states, more, words) in [
        // The guest does not let its agent report anything.
        (&[("ready", None)][..], None, root),
        (
            &[("starting", None), ("connected", None), READY],
            None,
            debian,
        ),
        (&[("ready", None), READY], None, debian),
        (&[("starting", None)], Some("--no-wait"), &["--", VM]),
        (
            &[("starting", None)],
            Some("--user=eve"),
            &["-l", "eve", "--", VM],
        ),
        (&[("absent", None)], None, &["--", VM]),
    ] {
        let args = ["vm", "ssh", "web"].into_iter().chain(more);
        let output = without(states).roost(&args.collect::<Vec<_>>()).await;
        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            said.contains("without --ssh-key"),
            words == debian,
            "{said}"
        );
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert!(lines.ends_with(words), "{text}");
        assert_eq!(lines.contains(&"-l"), words.contains(&"-l"), "{text}");
        // The guest has just started, so its ssh server may take a while.
        let waits = text.contains(" --greeted --timeout=");
        assert_eq!(waits, more != Some("--no-wait"), "{text}");
    }

    // The keys of a VM go with it.
    let hosts = node.write(&format!("state/roost/known_hosts/{VM}"), "a key");
    node.ok(&["vm", "delete", "web"]).await;
    assert!(!fs::exists(hosts).unwrap());
}
