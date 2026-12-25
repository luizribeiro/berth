use std::os::unix::net::UnixStream as StdUnixStream;

use berth_agent_proto::{ApiKey, GUEST_API_PORT, GUEST_HTTP_LIMITS};
use berth_api::{Problem, StreamChannel};
use berth_host::ctl::CtlStream;
use berth_transport::{
    ApiStream, Incoming, PeerIdentity, ServerLimits, UpgradeReply, accept_upgrade, request_upgrade,
    send, serve_stream,
};
use berth_vmm_proto::{GuestRefusal, GuestRefused};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming as Body},
    service::service_fn,
};

use super::*;

/// With an agent in the guest that has the key.
async fn greeted() -> (Rig, Proxy) {
    let (mut rig, proxy) = Rig::started().await;
    rig.greet().await;
    (rig, proxy)
}

impl Rig {
    async fn greet(&mut self) {
        self.agent = Some(self.agent().await);
    }

    /// What the sidecar does when a program in the guest calls the host.
    async fn call_as(&self, key: &ApiKey) -> UnixStream {
        let mut guest = self.call_silently().await;
        guest.write_all(key.as_bytes()).await.unwrap();
        guest
    }

    async fn call_silently(&self) -> UnixStream {
        let base = self.paths().vm_socket(&self.vm, SocketFile::VsockBase);
        let path = format!("{}_{GUEST_API_PORT}", base.display());
        UnixStream::connect(path).await.unwrap()
    }

    /// Through the agent.
    async fn call(&self) -> UnixStream {
        self.call_as(&self.agent.as_ref().unwrap().1).await
    }

    async fn open_door(&self, client: &CtlClient, policy: GuestPolicy) {
        client.set_guest_policy(policy).await;
        // Answered after the policy was taken.
        let probe = berth_vmm_proto::VmmCommand::Probe;
        client.command(probe, COMMAND).await.unwrap();
    }
}

async fn guest_stream(events: &mut CtlEvents) -> CtlStream {
    event(events, |event| match event {
        CtlEvent::Guest(stream) => Some(stream),
        _ => None,
    })
    .await
}

async fn refusal(events: &mut CtlEvents) -> GuestRefused {
    event(events, |event| match event {
        CtlEvent::Refused(refused) => Some(refused),
        _ => None,
    })
    .await
}

async fn status(guest: &mut UnixStream) -> (u16, String) {
    let mut answer = String::new();
    within(guest.read_to_string(&mut answer)).await.unwrap();
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    (status, answer)
}

const GET: &[u8] = b"GET /v1/vms HTTP/1.1\r\nhost: berth\r\n\r\n";
const UPGRADE: &str = "GET /v1/vms/web/console HTTP/1.1\r\nhost: b\r\nconnection: upgrade\r\n\
                       upgrade: websocket\r\n\r\n";

/// What berthd does with a request of a guest.
async fn berthd(stream: CtlStream) {
    let service = service_fn(async |mut request: Request<Body>| {
        assert_eq!(request.headers()["host"], "berth");
        let body = |body: Bytes| BoxBody::new(Full::new(body));
        if request.uri().path().ends_with("/console") {
            let (reply, upgraded) = accept_upgrade(&mut request).unwrap();
            tokio::spawn(async move {
                let mut stream = ApiStream::server(upgraded.await.unwrap()).await;
                while let Ok(Some((channel, data))) = stream.recv().await {
                    assert_eq!(channel, StreamChannel::Stdin);
                    let _ = stream.send(StreamChannel::Stdout, data).await;
                }
            });
            return Ok::<_, hyper::Error>(reply.map(|_| body(Bytes::new())));
        }
        let received = request.collect().await?.to_bytes();
        Ok(Response::new(body(received)))
    });
    let incoming = Incoming {
        io: Box::new(stream),
        peer: PeerIdentity::Memory,
    };
    let limits = ServerLimits::default();
    serve_stream(incoming, service, limits, std::future::pending()).await;
}

#[tokio::test]
async fn requests_and_streams_reach_berthd_with_the_real_client_and_server() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let sent = Bytes::from(vec![b'x'; GUEST_HTTP_LIMITS.max_body]);
        let request = Request::post("/v1/vms")
            .header("host", "berth")
            .body(Full::new(sent.clone()))
            .unwrap();
        let call = async {
            let reply = send(Box::new(rig.call().await), request).await.unwrap();
            assert_eq!(reply.status(), StatusCode::OK);
            reply.collect().await.unwrap().to_bytes()
        };
        let serve = async { berthd(guest_stream(&mut events).await).await };
        assert!(within(async { tokio::join!(call, serve) }).await.0 == sent);

        let request = Request::get("/v1/vms/web/console?replay=5")
            .header("host", "berth")
            .body(Full::<Bytes>::default())
            .unwrap();
        let call = async {
            let reply = request_upgrade(Box::new(rig.call().await), request).await;
            let UpgradeReply::Accepted(io) = reply.unwrap() else {
                panic!("no upgrade");
            };
            let mut stream = ApiStream::client(io).await;
            for text in ["ls\n", "exit\n"] {
                let data = Bytes::from_static(text.as_bytes());
                stream
                    .send(StreamChannel::Stdin, data.clone())
                    .await
                    .unwrap();
                let echo = stream.recv().await.unwrap().unwrap();
                assert_eq!(echo, (StreamChannel::Stdout, data));
            }
            stream.close().await.unwrap();
        };
        let serve = async { berthd(guest_stream(&mut events).await).await };
        within(async { tokio::join!(call, serve) }).await;
    })
    .await;
}

#[tokio::test]
async fn the_door_is_closed_without_a_policy() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let refused = async || {
            let mut guest = rig.call().await;
            guest.write_all(GET).await.unwrap();
            let (status, answer) = status(&mut guest).await;
            assert_eq!(status, 503);
            let body = answer.split("\r\n\r\n").nth(1).unwrap();
            serde_json::from_str::<Problem>(body).unwrap();
        };
        refused().await;
        let (client, mut events) = rig.connect().await;
        refused().await;
        let disabled = GuestPolicy {
            self_enabled: false,
            ..rig.policy()
        };
        rig.open_door(&client, disabled).await;
        refused().await;
        // One that was meant for another run of the VM.
        let stale = GuestPolicy {
            incarnation: Incarnation::new(UnixMillis(9), [9; 10]),
            ..rig.policy()
        };
        rig.open_door(&client, stale).await;
        refused().await;

        rig.open_door(&client, rig.policy()).await;
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        let mut request = [0; 64];
        let count = within(stream.read(&mut request)).await.unwrap();
        assert!(request[..count].starts_with(b"GET /v1/vms HTTP/1.1\r\nhost: berth\r\n"));

        drop((client, events, stream));
        sleep(Duration::from_millis(100)).await;
        refused().await;
    })
    .await;
}

#[tokio::test]
async fn bad_requests_are_answered_and_reported() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        for (request, wanted, reason) in [
            (
                "GET /v1/vms?token=secret HTTP/1.1\r\nhost: b\r\nberth-on-behalf: root\r\n\r\n",
                400,
                GuestRefusal::RefusedHeader,
            ),
            (
                "PUT /v1/x HTTP/1.1\r\nhost: b\r\ncontent-length: 2000000\r\n\r\nxxxx",
                413,
                GuestRefusal::TooLarge,
            ),
            ("\u{16}\u{3}\u{1}\n", 400, GuestRefusal::Malformed),
        ] {
            let mut guest = rig.call().await;
            guest.write_all(request.as_bytes()).await.unwrap();
            assert_eq!(status(&mut guest).await.0, wanted, "{request:?}");
            let refused = refusal(&mut events).await;
            assert_eq!(refused.reason, reason);
            assert!(!refused.path_prefix.contains("secret"));
        }
    })
    .await;
}

/// A guest that misbehaves all the time must not become traffic for berthd.
#[tokio::test]
async fn refusals_are_counted_not_repeated() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        for _ in 0..50 {
            let mut guest = rig.call().await;
            guest.write_all(b"x\n").await.unwrap();
            assert_eq!(status(&mut guest).await.0, 400);
        }
        let (mut count, mut frames) = (0, 0);
        while count < 50 {
            count += refusal(&mut events).await.count;
            frames += 1;
        }
        assert_eq!(count, 50);
        assert!(frames <= 5, "{frames}");
    })
    .await;
}

#[tokio::test]
async fn a_guest_has_a_budget() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        let budget = GuestBudget {
            requests_per_second: 1,
            burst: 5,
            concurrent: 3,
        };
        let policy = GuestPolicy {
            budget,
            ..rig.policy()
        };
        rig.open_door(&client, policy).await;
        let mut running = Vec::new();
        for _ in 0..3 {
            let mut guest = rig.call().await;
            guest.write_all(GET).await.unwrap();
            running.push((guest, guest_stream(&mut events).await));
        }
        let refused = async || {
            let mut guest = rig.call().await;
            guest.write_all(GET).await.unwrap();
            assert_eq!(status(&mut guest).await.0, 429);
        };
        refused().await;
        assert_eq!(refusal(&mut events).await.reason, GuestRefusal::OverBudget);
        // The same policy again, as after a restart of berthd, fills nothing up.
        rig.open_door(&client, policy).await;

        // berthd answers all, and there is room for two more, but only so soon.
        for (mut guest, mut stream) in running {
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            drop(stream);
            assert_eq!(status(&mut guest).await.0, 200);
        }
        for _ in 0..2 {
            let mut guest = rig.call().await;
            guest.write_all(GET).await.unwrap();
            drop(guest_stream(&mut events).await);
        }
        refused().await;
    })
    .await;
}

/// Any user of a guest can open a connection to the host, whatever the guest's agent allows.
#[tokio::test]
async fn somebody_in_the_guest_without_the_key_is_refused() {
    local(async {
        let (mut rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let mut refused = async |mut guest: UnixStream| {
            guest.shutdown().await.unwrap();
            let (status, answer) = status(&mut guest).await;
            assert_eq!(status, 403);
            assert!(answer.contains("/run/berth/guest-api.sock"), "{answer}");
            let next = event(&mut events, |event| match event {
                CtlEvent::Refused(refused) => Some(refused.reason),
                CtlEvent::Guest(_) => panic!("berthd got the request"),
                _ => None,
            });
            assert_eq!(next.await, GuestRefusal::WithoutKey);
        };
        // As from a program that knows of no key.
        for request in [&b"GET / HTTP/1.1\r\n\r\n"[..], GET] {
            let mut guest = rig.call_silently().await;
            guest.write_all(request).await.unwrap();
            refused(guest).await;
        }

        let (agent, old) = rig.agent.take().unwrap();
        drop(agent);
        rig.greet().await;
        let mut guest = rig.call_as(&old).await;
        guest.write_all(GET).await.unwrap();
        refused(guest).await;
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        guest_stream(&mut events).await;
    })
    .await;
}

#[tokio::test]
async fn somebody_who_opens_many_connections_does_not_keep_the_agent_out() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let mut silent = Vec::new();
        for _ in 0..200 {
            silent.push(rig.call_silently().await);
        }
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        guest_stream(&mut events).await;
        // The first ones made room for others.
        assert_eq!(within(silent[0].read(&mut [0])).await.unwrap(), 0);
    })
    .await;
}

#[tokio::test]
async fn connections_that_say_nothing_are_limited() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let mut idle = Vec::new();
        for _ in 0..GUEST_HTTP_LIMITS.max_conns {
            idle.push(rig.call().await);
        }
        let mut guest = rig.call().await;
        assert_eq!(status(&mut guest).await.0, 429);
        let reason = refusal(&mut events).await.reason;
        assert_eq!(reason, GuestRefusal::TooManyConnections);
        idle.pop();
        sleep(Duration::from_millis(50)).await;
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        guest_stream(&mut events).await;
    })
    .await;
}

/// berthd refuses some requests by their head alone, and then does not read the rest.
#[tokio::test]
async fn an_answer_before_the_end_of_the_request_reaches_the_guest() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        for size in [1, GUEST_HTTP_LIMITS.max_body] {
            let head =
                format!("POST /v1/vms HTTP/1.1\r\nhost: b\r\ncontent-length: {size}\r\n\r\n");
            let ask = async {
                let mut guest = rig.call().await;
                guest.write_all(head.as_bytes()).await.unwrap();
                guest.write_all(&vec![b'x'; size]).await.unwrap();
                status(&mut guest).await.0
            };
            let refuse = async {
                let mut stream = guest_stream(&mut events).await;
                stream.read_exact(&mut [0; 16]).await.unwrap();
                let answer = b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n";
                stream.write_all(answer).await.unwrap();
            };
            let (status, ()) = within(async { tokio::join!(ask, refuse) }).await;
            assert_eq!(status, 403, "{size}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_guest_that_has_said_everything_gets_its_answer() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        guest.shutdown().await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        sleep(Duration::from_millis(50)).await;
        let answer = b"HTTP/1.1 200 OK\r\n\r\nfine";
        stream.write_all(answer).await.unwrap();
        drop(stream);
        assert_eq!(status(&mut guest).await.0, 200);

        // One that is gone is not waited for.
        let mut guest = rig.call().await;
        guest.write_all(GET).await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        drop(guest);
        within(stream.read_to_end(&mut Vec::new())).await.unwrap();
    })
    .await;
}

/// Neither side reads, so nothing but the guest's end tells that it is over.
#[tokio::test]
async fn a_guest_that_leaves_a_full_stream_is_noticed() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        let mut policy = rig.policy();
        policy.budget.concurrent = 1;
        rig.open_door(&client, policy).await;
        let mut guest = rig.call().await;
        guest.write_all(UPGRADE.as_bytes()).await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        let agreed = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        stream.write_all(agreed).await.unwrap();
        within(guest.read_exact(&mut vec![0; agreed.len()]))
            .await
            .unwrap();
        // A masked frame of 125 bytes.
        let frame = [&[0x82, 0x80 | 125][..], &[0; 4 + 125]].concat();
        fill(&mut guest, &frame).await;
        drop(guest);

        // The budget allows one at a time.
        let next = async {
            loop {
                let mut guest = rig.call().await;
                guest.write_all(GET).await.unwrap();
                let answer = timeout(Duration::from_millis(300), status(&mut guest)).await;
                match answer {
                    Ok((status, _)) => assert_eq!(status, 429),
                    Err(_) => return,
                }
            }
        };
        within(next).await;
    })
    .await;
}

/// What a guest hides behind a request never reaches berthd.
#[tokio::test]
async fn nothing_can_be_smuggled() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let second = "DELETE /v1/vms/web HTTP/1.1\r\nhost: b\r\nberth-on-behalf: root\r\n\r\n";
        for first in [
            "GET / HTTP/1.1\r\nhost: b\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: b\r\ncontent-length: 2\r\n\r\n{}",
            UPGRADE,
        ] {
            let mut guest = rig.call().await;
            guest
                .write_all((first.to_owned() + second).as_bytes())
                .await
                .unwrap();
            let mut stream = guest_stream(&mut events).await;
            let mut seen = Vec::new();
            let read = async { while within(stream.read_buf(&mut seen)).await.unwrap() > 0 {} };
            // berthd does not agree to the upgrade, or takes its time.
            let _ = timeout(Duration::from_millis(100), read).await;
            assert!(!String::from_utf8_lossy(&seen).contains("DELETE"));
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            let _ = timeout(Duration::from_millis(100), stream.read_buf(&mut seen)).await;
            assert!(!String::from_utf8_lossy(&seen).contains("DELETE"));
        }

        // After an upgrade there are only frames.
        let mut guest = rig.call().await;
        guest.write_all(UPGRADE.as_bytes()).await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .await
            .unwrap();
        let mut seen = Vec::new();
        while !seen.ends_with(b"\r\n\r\n") {
            within(stream.read_buf(&mut seen)).await.unwrap();
        }
        seen.clear();
        guest.write_all(second.as_bytes()).await.unwrap();
        within(stream.read_to_end(&mut seen)).await.unwrap();
        assert_eq!(seen, b"");
    })
    .await;
}

#[tokio::test]
async fn a_guest_that_waits_is_told_to_go_on() {
    local(async {
        let (rig, _proxy) = greeted().await;
        let (client, mut events) = rig.connect().await;
        rig.open_door(&client, rig.policy()).await;
        let mut guest = rig.call().await;
        let head =
            b"POST / HTTP/1.1\r\nhost: b\r\nexpect: 100-continue\r\ncontent-length: 2\r\n\r\n";
        guest.write_all(head).await.unwrap();
        let mut go = [0; 25];
        within(guest.read_exact(&mut go)).await.unwrap();
        assert_eq!(&go, b"HTTP/1.1 100 Continue\r\n\r\n");
        guest.write_all(b"{}").await.unwrap();
        let mut stream = guest_stream(&mut events).await;
        let mut seen = Vec::new();
        while !seen.ends_with(b"{}") {
            assert!(within(stream.read_buf(&mut seen)).await.unwrap() > 0);
        }
    })
    .await;
}

/// The control socket must not be a way around the filter: the guest cannot reach it at all, and
/// only the sidecar reaches this one.
#[tokio::test]
async fn the_sockets_belong_to_the_vm() {
    local(async {
        use std::os::unix::fs::PermissionsExt;
        let (rig, _proxy) = greeted().await;
        let base = rig.paths().vm_socket(&rig.vm, SocketFile::VsockBase);
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let door = format!("{}_{GUEST_API_PORT}", base.display());
        assert_eq!(mode(door.as_ref()), 0o600);
        assert_eq!(mode(&rig.paths().control_socket(&rig.vm)), 0o660);
        drop(StdUnixStream::connect(door).unwrap());
    })
    .await;
}
