//! Whoever holds a stream open is still asked whether it may.

use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;
use http_body_util::Full;
use roost_api::{OpSpec, PayloadKind, StreamChannel, Vm, ops};
use roost_auth::{BodyDigest, PolicyKind, PolicySpec, ProjectSpec, RequestTarget};
use roost_fleet_core::RosterOp;
use roost_transport::{ApiStream, StreamError, UpgradeReply, request_upgrade};
use serde_json::{Value, json};

use crate::fakes::LOGOUT;
use crate::guests::{created, grant_with};
use crate::world::{Caller, PATIENCE, World, acl, name, present, request, root, user};

pub async fn open(world: &World, caller: Caller, spec: &OpSpec, vm: &Vm) -> Result<ApiStream, u16> {
    let mut request = world.call(spec, vm);
    if let (Some(signer), Some(key)) = (caller.signer(), caller.key()) {
        let proof = world.proof(signer, spec, &request);
        present(&mut request, &proof, &key);
    }
    let io = world.connect(world.peer(caller));
    match request_upgrade(io, request.map(Full::new)).await.unwrap() {
        UpgradeReply::Accepted(io) => Ok(ApiStream::client(io).await),
        UpgradeReply::Refused(reply) => Err(reply.status().as_u16()),
    }
}

async fn echo(stream: &mut ApiStream, text: &'static str) -> Result<Bytes, StreamError> {
    let data = Bytes::from_static(text.as_bytes());
    stream.send(StreamChannel::Stdin, data).await?;
    let heard = tokio::time::timeout(PATIENCE, stream.recv()).await;
    Ok(heard.expect("the guest says nothing")?.expect("it ended").1)
}

/// How the stream ends when the other side ends it.
async fn end(mut stream: ApiStream) -> StreamError {
    loop {
        match tokio::time::timeout(PATIENCE, stream.recv()).await {
            Err(_) => panic!("the stream stays open"),
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => panic!("the stream ended as if it were finished"),
            Ok(Err(error)) => return error,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_with_the_right_to_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/vms/{}", web.metadata.id);
    for spec in [
        ops::VM_CONSOLE.spec,
        ops::VM_EXEC.spec,
        ops::VM_CONNECT.spec,
    ] {
        assert_eq!(spec.reply, PayloadKind::Upgrade);
        let refused = open(&world, Caller::ForeignOperator, spec, &web).await;
        assert_eq!(refused.err(), Some(403), "{}", spec.id);

        world
            .fleet
            .put("oscar-web", &acl(&path, user("oscar"), "operator"));
        let opened = open(&world, Caller::ForeignOperator, spec, &web).await;
        let mut stream = opened.unwrap_or_else(|status| panic!("{} {status}", spec.id));
        assert_eq!(echo(&mut stream, "one").await.unwrap(), "one");
        // A change that is not about the caller does not disturb anybody.
        let project = PolicySpec::Project(ProjectSpec::default());
        world
            .fleet
            .put(&format!("p-{}", rand::random::<u32>()), &project);
        assert_eq!(echo(&mut stream, "two").await.unwrap(), "two");

        world.fleet.apply(RosterOp::DeletePolicy {
            kind: PolicyKind::Acl,
            name: name("oscar-web"),
        });
        let ended = end(stream).await;
        assert!(matches!(&ended, StreamError::Ended(_)), "{ended:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_reads_nothing_cannot_keep_a_command_running() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let path = format!("/vms/{}", web.metadata.id);
    let rule = acl(&path, user("oscar"), "operator");
    world.fleet.put("oscar-web", &rule);
    let opened = open(&world, Caller::ForeignOperator, ops::VM_EXEC.spec, &web).await;
    let mut stream = opened.unwrap();
    let mut open = world.streams.subscribe();
    assert_eq!(*open.borrow_and_update(), 1);
    // Everything that is sent comes back, until nothing between here and the guest takes more.
    let is_full = Duration::from_millis(500);
    while let Ok(sent) = tokio::time::timeout(
        is_full,
        stream.send(StreamChannel::Stdin, Bytes::from(vec![0; 32 << 10])),
    )
    .await
    {
        sent.unwrap();
    }

    world.fleet.apply(RosterOp::DeletePolicy {
        kind: PolicyKind::Acl,
        name: name("oscar-web"),
    });
    let ended = tokio::time::timeout(PATIENCE, open.wait_for(|open| *open == 0)).await;
    ended.expect("the command keeps running").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_device_loses_what_it_has_open() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let spec = ops::VM_CONSOLE.spec;
    let mut stream = open(&world, Caller::Admin, spec, &web).await.unwrap();
    assert_eq!(echo(&mut stream, "one").await.unwrap(), "one");
    let id = Caller::Admin.signer().unwrap();
    let mut revoke = request(
        "POST",
        &format!("/v1/access/keys/{id}/revoke"),
        &Value::Null,
    );
    *revoke.method_mut() = ops::KEY_REVOKE.spec.method.key().parse().unwrap();
    let revoked = world.send(root(), revoke).await;
    assert!(
        revoked.status.is_success(),
        "{} {}",
        revoked.status,
        revoked.body
    );
    let ended = end(stream).await;
    assert!(matches!(&ended, StreamError::Ended(_)), "{ended:?}");
}

/// The next run of the VM is another guest, so nobody is left who could end the command.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_with_the_run_of_the_guest_that_opened_it() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    grant_with(&world, &web, &["vm.exec"], json!({})).await;
    let guest = world.guest_is(&web).await;
    let child = created(&world, guest, "first").await;
    let opened = open(&world, Caller::Guest, ops::VM_EXEC.spec, &child).await;
    let mut stream = opened.unwrap();
    assert_eq!(echo(&mut stream, "one").await.unwrap(), "one");
    let stop = format!("/v1/vms/{}/stop?force=true", web.metadata.id);
    let stopped = world
        .send(root(), request("POST", &stop, &Value::Null))
        .await;
    assert!(stopped.status.is_success(), "{}", stopped.body);
    let ended = end(stream).await;
    assert!(matches!(&ended, StreamError::Ended(_)), "{ended:?}");
    // It was not the child that ended.
    let opened = open(&world, Caller::Admin, ops::VM_EXEC.spec, &child).await;
    assert_eq!(echo(&mut opened.unwrap(), "two").await.unwrap(), "two");
}

/// More than all buffers hold, so neither side can wait until the other one is finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_console_carries_both_directions_at_once_until_the_guest_ends_it() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let spec = ops::VM_CONSOLE.spec;
    let stream = open(&world, Caller::Admin, spec, &web).await.unwrap();
    let (mut sender, mut receiver) = stream.split();
    let content: Bytes = (0..8_000_000_u32).map(|n| (n % 251) as u8).collect();
    let types = sender.send(StreamChannel::Stdin, content.clone());
    let reads = async {
        let mut heard = Vec::new();
        while heard.len() < content.len() {
            heard.extend(receiver.recv().await.unwrap().unwrap().1);
        }
        heard
    };
    let both = async { tokio::join!(types, reads) };
    let (typed, heard) = tokio::time::timeout(PATIENCE, both).await.unwrap();
    typed.unwrap();
    assert!(heard == content, "{} bytes came back", heard.len());

    // What the guest says last arrives before the end does.
    let logout = Bytes::from_static(LOGOUT.as_bytes());
    let typed = sender.send(StreamChannel::Stdin, logout.clone()).await;
    typed.unwrap();
    let last = tokio::time::timeout(PATIENCE, receiver.recv()).await;
    assert_eq!(last.unwrap().unwrap().unwrap().1, logout);
    let end = tokio::time::timeout(PATIENCE, receiver.recv()).await;
    assert_eq!(end.unwrap().unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_does_not_outlive_its_client() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let mut in_use = world.streams.subscribe();
    for says_so in [true, false] {
        let spec = ops::VM_CONSOLE.spec;
        let mut stream = open(&world, Caller::Admin, spec, &web).await.unwrap();
        assert_eq!(echo(&mut stream, "one").await.unwrap(), "one");
        assert_eq!(*in_use.borrow_and_update(), 1);
        if says_so {
            stream.close().await.unwrap();
        } else {
            drop(stream);
        }
        let ended = tokio::time::timeout(PATIENCE, in_use.wait_for(|open| *open == 0)).await;
        ended.expect("the guest still waits for it").unwrap();
    }
}

/// A console has nothing to control, and what the guest says is not for the client to send.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_sends_only_what_the_stream_takes() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for (spec, channel, taken) in [
        (ops::VM_CONSOLE.spec, StreamChannel::Control, false),
        (ops::VM_CONNECT.spec, StreamChannel::Control, true),
        (ops::VM_EXEC.spec, StreamChannel::Control, true),
        (ops::VM_CONSOLE.spec, StreamChannel::Stdout, false),
        (ops::VM_EXEC.spec, StreamChannel::Stderr, false),
    ] {
        let mut stream = open(&world, Caller::Root, spec, &web).await.unwrap();
        stream
            .send(channel, Bytes::from_static(b"{}"))
            .await
            .unwrap();
        if taken {
            assert_eq!(echo(&mut stream, "x").await.unwrap(), "{}");
        } else {
            let ended = end(stream).await;
            assert!(matches!(&ended, StreamError::Ended(_)), "{ended:?}");
        }
    }
}

/// What passes a port forward does not depend on the guest's agent, or on what it allows.
#[tokio::test(flavor = "multi_thread")]
async fn the_audit_log_names_the_way_into_a_guest() {
    let world = World::new().await;
    let web = world.vm("web").await;
    for (spec, passes) in [(ops::VM_CONNECT.spec, true), (ops::VM_EXEC.spec, false)] {
        let _stream = open(&world, Caller::Admin, spec, &web).await.unwrap();
        let log = world.audit().await;
        let mut notes = log.iter().filter(|record| record.op == spec.id);
        let named = notes.any(|record| {
            record.is_allowed()
                && record
                    .target
                    .contains("through the port forward 127.0.0.1:40022")
        });
        assert_eq!(named, passes, "{log:?}");
    }
}

/// A request for a stream is signed for one node and one path like every other.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_needs_a_proof_for_exactly_this_stream() {
    let world = World::new().await;
    let web = world.vm("web").await;
    let spec = ops::VM_EXEC.spec;
    let (signer, key) = (
        Caller::Admin.signer().unwrap(),
        Caller::Admin.key().unwrap(),
    );
    let call = world.call(spec, &web);
    let proof = world.proof(signer, spec, &call);
    assert_eq!(proof.body, BodyDigest::Empty);
    let other_command = {
        let mut proof = proof.clone();
        proof.path_and_query = proof.path_and_query.replace("true", "false");
        proof
    };
    let other_node = {
        let mut proof = proof.clone();
        proof.target = RequestTarget::Node(world.attic);
        proof
    };
    let no_stream = {
        let mut proof = proof.clone();
        proof.headers = roost_auth::headers_digest(&[]);
        proof
    };
    for proof in [other_command, other_node, no_stream] {
        let mut request = call.clone();
        present(&mut request, &proof, &key);
        let answer = world.send(world.peer(Caller::Admin), request).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{}", answer.body);
    }
}
