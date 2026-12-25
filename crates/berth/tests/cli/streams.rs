//! Commands that talk to a guest. Only the ones without a terminal; those are in `terminal`.

use std::{process::Stdio, time::Duration};

use berth_api::{ProblemCode, StreamChannel};
use berth_types::StreamControl;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::server::{Answer, Node, problem, stream};

fn control(message: &StreamControl) -> bytes::Bytes {
    serde_json::to_vec(message).unwrap().into()
}

fn is(data: &[u8], message: &StreamControl) -> bool {
    serde_json::from_slice::<StreamControl>(data).unwrap() == *message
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
    let output = node.berth_with(&args, b"hello\n").await;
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
async fn a_command_that_was_lost_has_an_unknown_outcome() {
    let node = Node::start(|_| stream(async |stream| drop(stream.close().await)));
    let error = node.fails(&["vm", "exec", "web", "true"], 5).await;
    assert!(error.contains("before the command"), "{error}");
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
    let output = node.berth_with(&args, b"\x1d.\x03end").await;
    assert_eq!(output.stdout, b"\x1d.\x03end");
    assert!(output.status.success());
    assert_eq!(node.last("vm.console").query("replayBytes"), Some("100"));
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
