//! Whoever holds a stream open is still asked whether it may.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::StatusCode;
use http_body_util::Full;
use roost_api::{OpSpec, PayloadKind, Problem, ProblemCode, StreamChannel, Vm, ops};
use roost_auth::{
    BodyDigest, OwnerLink, PolicyKind, PolicySpec, ProjectSpec, RequestTarget, Signed,
};
use roost_fleet_core::{RosterOp, VmRecord};
use roost_service::{ForwardReply, testing::key};
use roost_transport::{ApiStream, Io, StreamError, UpgradeReply, request_upgrade};
use roost_types::{Manager, VmId, VmRef};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::Notify,
};

use crate::fakes::LOGOUT;
use crate::guests::{created, grant_with};
use crate::world::{ATTIC, Caller, PATIENCE, World, acl, name, present, request, root, user};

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

/// How often the guest of a VM got something under a grant, and whether it still has it.
fn asked(world: &World, vm: &Vm) -> (usize, bool) {
    let asking = world.asking.lock().unwrap();
    let asked = asking.get(&vm.metadata.id.parse().unwrap());
    asked.map_or((0, false), |asked| (asked.times, asked.now.is_any()))
}

/// It got one more thing, and has it still.
async fn until_asked(world: &World, vm: &Vm, times: usize) {
    let since = Instant::now();
    // The answer can be there before the node has counted it.
    while asked(world, vm).0 < times {
        assert!(since.elapsed() < PATIENCE, "it does not count");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Nothing ends it but the guest.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(asked(world, vm), (times, true));
}

/// A guest is in use for as long as it has something open.
async fn asks_no_more(world: &World, vm: &Vm) {
    let since = Instant::now();
    while asked(world, vm).1 {
        assert!(since.elapsed() < PATIENCE, "it counts for ever");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A runner may do nothing but wait for its workers, and nobody else uses it meanwhile.
///
/// shows vm.idle on any
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_gets_something_under_a_grant_uses_its_own_vm() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    let guest = world.guest_is(&web).await;
    let get = async |path: &str| world.send(guest, request("GET", path, &Value::Null)).await;
    let list = ops::VM_LIST.spec.path;
    assert_eq!(get(list).await.status, StatusCode::OK);
    assert_eq!(asked(&world, &web), (0, false), "it has no grant");
    grant_with(&world, &web, &["vm.exec"], json!({})).await;
    assert!(get(ops::SELF_GET.spec.path).await.status.is_success());
    assert_eq!(asked(&world, &web), (0, false), "every guest may ask that");
    assert_eq!(get(list).await.status, StatusCode::OK);
    assert_eq!(asked(&world, &web), (1, false));

    let child = created(&world, guest, "first").await;
    let before = asked(&world, &web).0;
    assert!(before > 1);
    let opened = open(&world, Caller::Guest, ops::VM_EXEC.spec, &child).await;
    let stream = opened.unwrap();
    until_asked(&world, &web, before + 1).await;
    drop(stream);
    asks_no_more(&world, &web).await;

    // Whoever asks from outside is not in the VM.
    let mine = format!("/v1/vms/{}", child.metadata.id);
    world
        .send(root(), request("GET", &mine, &Value::Null))
        .await;
    assert_eq!(asked(&world, &web), (before + 1, false));
    assert_eq!(world.asking.lock().unwrap().len(), 1);
}

/// It would keep its VM up for ever by asking again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_refused_does_not_use_its_vm() {
    let world = World::with_ledger().await;
    let (web, other) = (world.vm("web").await, world.vm("other").await);
    grant_with(&world, &web, &["vm.delete"], json!({})).await;
    let guest = world.guest_is(&web).await;
    let child = created(&world, guest, "first").await;
    let manager = Manager::on(name("nix"), world.attic);
    let id = child.metadata.id.parse().unwrap();
    world.managers.lock().unwrap().insert(id, manager);
    let before = asked(&world, &web);
    let stop = |vm: &Vm| format!("/v1/vms/{}/stop", vm.metadata.id);
    let missing = "/v1/vms/01900000-0000-7000-8000-000000000000";
    let short = json!({ "limits": { "vm": { "ttlSeconds": 30 } } });
    let short = PolicySpec::Settings(serde_json::from_value(short).unwrap());
    world.fleet.put("fleet", &short);
    let second = |seconds: u64| {
        json!({ "name": "second", "project": "lab", "spec": {
            "deleteAfterSeconds": seconds, "nics": {}, "cpu": { "vcpus": 1 },
            "memory": { "mib": 128 },
        } })
    };
    for (method, path, body, status) in [
        (
            "GET",
            format!("/v1/vms/{}", other.metadata.id),
            &Value::Null,
            403,
        ),
        // Its grant does not let it stop what it made.
        ("POST", stop(&child), &Value::Null, 403),
        ("DELETE", format!("/v1/vms/{id}"), &Value::Null, 409),
        ("GET", missing.to_owned(), &Value::Null, 403),
        // The service refuses these after the grant has allowed them.
        (
            "POST",
            ops::VM_CREATE.spec.path.to_owned(),
            &second(30),
            403,
        ),
        (
            "POST",
            ops::VM_CREATE.spec.path.to_owned(),
            &second(60),
            422,
        ),
        ("POST", ops::VM_CREATE.spec.path.to_owned(), &json!(7), 400),
    ] {
        let answer = world.send(guest, request(method, &path, body)).await;
        assert_eq!(answer.status, status, "{path}: {}", answer.body);
        assert_eq!(asked(&world, &web), before, "{path}");
    }
}

/// Only the node of the guest knows its VM, so it counts what it passes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_works_with_another_node_uses_its_vm_here() {
    let world = World::with_ledger().await;
    let web = world.vm("web").await;
    grant_with(&world, &web, &["vm.exec", "vm.read"], json!({})).await;
    let guest = world.guest_is(&web).await;
    let mut child = created(&world, guest, "first").await;
    let chain = async |vm: &Vm| {
        let vms = world.deps.late.vms().unwrap();
        let vm = VmRef::Id(vm.metadata.id.parse().unwrap());
        vms.target(&vm, &name("lab")).await.unwrap().chain.unwrap()
    };
    // One like it that the other node has.
    let far = VmId::new(world.deps.clock.now(), [7; 10]);
    let record = world.record(far, name("far"), &key(ATTIC));
    let mut record = VmRecord::clone(&record.verify(record.claimed_key()).unwrap());
    let link = OwnerLink {
        vm: far,
        node: world.attic,
        ..chain(&child).await.this().clone()
    };
    record.chain = chain(&web).await.child(link).unwrap();
    let record = Signed::sign(&record, &key(ATTIC)).unwrap();
    world.fleet.records.lock().unwrap().push(record);
    child.metadata.id = far.to_string();

    let before = asked(&world, &web).0;
    let answers = |answer| *world.fleet.answer.lock().unwrap() = Some(answer);
    let mine = format!("/v1/vms/{far}");
    for (code, counts) in [
        (Some(ProblemCode::Forbidden), 0),
        (Some(ProblemCode::NotFound), 0),
        (Some(ProblemCode::ManagedByOther), 0),
        (Some(ProblemCode::Conflict), 0),
        (Some(ProblemCode::RateLimited), 0),
        (Some(ProblemCode::NoCapacity), 0),
        (None, 1),
        // Its guest is at work, or something else with it.
        (Some(ProblemCode::Locked), 2),
        (Some(ProblemCode::GuestRefused), 3),
        (Some(ProblemCode::HostUnreachable), 4),
    ] {
        let (status, body) = code.map_or((200, json!({})), |code| {
            let problem = Problem::new(code, "no");
            (problem.status, serde_json::to_value(problem).unwrap())
        });
        answers(ForwardReply::Response {
            status,
            headers: Vec::new(),
            body: body.to_string().into(),
        });
        let get = request("GET", &mine, &Value::Null);
        assert_eq!(world.send(guest, get).await.status, status);
        assert_eq!(asked(&world, &web), (before + counts, false), "{code:?}");
    }
    let (theirs, far_side) = tokio::io::duplex(1 << 16);
    answers(ForwardReply::Upgraded(Box::new(theirs)));
    let opened = open(&world, Caller::Guest, ops::VM_EXEC.spec, &child).await;
    let stream = opened.unwrap();
    until_asked(&world, &web, before + 5).await;
    drop((stream, far_side));
    asks_no_more(&world, &web).await;
}

/// A node that is finished and reads no more.
struct Deaf(Arc<Notify>);

impl AsyncWrite for Deaf {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        self.0.notify_one();
        Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A command in a VM of another node, to which `remote` leads.
async fn far_command(remote: impl Io + 'static) -> ApiStream {
    let world = World::new().await;
    let mut vm = world.vm("web").await;
    let far = VmId::new(world.deps.clock.now(), [7; 10]);
    let record = world.record(far, name("far"), &key(ATTIC));
    world.fleet.records.lock().unwrap().push(record);
    vm.metadata.id = far.to_string();
    *world.fleet.answer.lock().unwrap() = Some(ForwardReply::Upgraded(Box::new(remote)));
    let opened = open(&world, Caller::Root, ops::VM_EXEC.spec, &vm).await;
    opened.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn what_another_node_says_last_arrives_after_it_has_stopped_listening() {
    let (says, heard) = tokio::io::duplex(1 << 16);
    let refuses = Arc::new(Notify::new());
    let mut stream = far_command(tokio::io::join(heard, Deaf(refuses.clone()))).await;
    let typed = Bytes::from_static(b"too late");
    stream.send(StreamChannel::Stdin, typed).await.unwrap();
    let refused = tokio::time::timeout(PATIENCE, refuses.notified()).await;
    refused.expect("nothing was passed on");

    let mut node = ApiStream::server(Box::new(says)).await;
    let words = Bytes::from_static(b"done");
    (node.send(StreamChannel::Stdout, words.clone()).await).expect("nobody listens any more");
    node.close().await.unwrap();
    let last = tokio::time::timeout(PATIENCE, stream.recv()).await;
    assert_eq!(last.unwrap().unwrap(), Some((StreamChannel::Stdout, words)));
    let end = tokio::time::timeout(PATIENCE, stream.recv()).await;
    assert_eq!(end.unwrap().unwrap(), None);
}

/// Otherwise the command would run on the other node until somebody ended it there.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_dies_ends_a_command_elsewhere_that_reads_nothing() {
    let (theirs, mut prints) = tokio::io::duplex(1 << 10);
    let mut stream = far_command(theirs).await;
    let is_full = Duration::from_millis(500);
    let typed = Bytes::from(vec![0; 32 << 10]);
    while let Ok(sent) =
        tokio::time::timeout(is_full, stream.send(StreamChannel::Stdin, typed.clone())).await
    {
        sent.unwrap();
    }
    drop(stream);

    let refused = async { while prints.write_all(&[0; 512]).await.is_ok() {} };
    let refused = tokio::time::timeout(PATIENCE, refused).await;
    refused.expect("the command keeps running");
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
