//! Commands that talk to a guest. Only the ones without a terminal; those are in `terminal`.

use std::{process::Stdio, time::Duration};

use berth_api::StreamChannel;
use rustix::process::{Pid, Signal, kill_process};
use tokio::io::AsyncReadExt;

use crate::server::{Node, stream};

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
