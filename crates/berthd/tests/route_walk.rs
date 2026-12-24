//! Every operation, asked by everybody who can call so far.
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};

use berth_api::{
    AuditRecord, AuthKind, List, OPS, OpSpec, PROOF_HEADER, PayloadKind, Problem, ProblemCode,
    Verdict, Vm,
};
use berth_auth::{BodyDigest, RequestTarget, Signer, SignerId, SoftwareKey, TargetKind};
use berth_client::{ProofScope, RequestSigner};
use berth_host::FakeEffects;
use berth_hostfx::Paths;
use berth_privd_proto::HostMode;
use berth_service::{Backend, Deps, Late, NodeConfig, NodeIdentity, SystemClock};
use berth_store::Store;
use berth_transport::{Incoming, MemoryTransport, PeerIdentity, ServerLimits, send, serve_stream};
use berth_types::{Blake3, DeviceId, InviteId, NodeId};
use berthd::{api::Api, wiring::wire};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Node {
    _root: TempDir,
    deps: Deps,
    api: Arc<Api>,
}

/// Whoever runs berthd administers it.
fn admin() -> PeerIdentity {
    local(rustix::process::geteuid().as_raw())
}

fn stranger() -> PeerIdentity {
    local(rustix::process::geteuid().as_raw() + 1)
}

fn local(uid: u32) -> PeerIdentity {
    PeerIdentity::Unix {
        uid,
        gid: uid,
        pid: None,
    }
}

async fn node() -> Node {
    let root = tempfile::Builder::new()
        .prefix("berth-test-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = root.path().to_str().unwrap().to_owned();
    let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), home.clone()));
    let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
    let key = SoftwareKey::generate(&mut rand::rng());
    let deps = Deps {
        store: Store::in_memory().unwrap(),
        host: Arc::new(FakeEffects::new(paths).unwrap()),
        clock: Arc::new(SystemClock::default()),
        node: NodeIdentity {
            id: NodeId::from_digest(&key.public().digest()),
            name: "attic".parse().unwrap(),
            signer: Arc::new(key),
            transport_key: berth_transport_iroh::endpoint_key(&[7; 32]),
        },
        config: Arc::new(NodeConfig::default()),
        backend: Backend::Fake,
        late: Late::default(),
    };
    wire(&deps, Arc::new(MemoryTransport::default()))
        .await
        .unwrap();
    Node {
        _root: root,
        api: Arc::new(Api::new(deps.clone())),
        deps,
    }
}

impl Node {
    async fn send(&self, peer: PeerIdentity, request: Request<Full<Bytes>>) -> (StatusCode, Value) {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let api = self.api.clone();
        let service = service_fn(move |request| {
            let api = api.clone();
            async move { Ok::<_, Infallible>(api.respond(request).await) }
        });
        let incoming = Incoming {
            io: Box::new(theirs),
            peer,
        };
        tokio::spawn(async move {
            let forever = std::future::pending();
            serve_stream(incoming, service, ServerLimits::default(), forever).await;
        });
        let reply = send(Box::new(ours), request).await.unwrap();
        let status = reply.status();
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn audit(&self) -> Vec<AuditRecord> {
        let request = request(Method::GET, "/v1/audit", &Value::Null);
        let (status, body) = self.send(admin(), request).await;
        assert_eq!(status, StatusCode::OK);
        let list: List<AuditRecord> = serde_json::from_value(body).unwrap();
        list.items
    }
}

fn request(method: Method, path: &str, body: &Value) -> Request<Full<Bytes>> {
    let body = if body.is_null() {
        Bytes::new()
    } else {
        body.to_string().into()
    };
    let mut request = Request::new(Full::new(body));
    *request.method_mut() = method;
    *request.uri_mut() = path.parse().unwrap();
    request
}

/// A request that is well formed wherever the skeleton reads it.
fn call(spec: &OpSpec) -> Request<Full<Bytes>> {
    let digest = "0".repeat(64);
    let id = "01900000-0000-7000-8000-000000000000";
    let key = SignerId::Device(DeviceId::from_digest(&Blake3::of(b"some")));
    let key = key.to_string();
    let invite = InviteId::from_digest(&Blake3::of(b"some")).to_string();
    let path = spec
        .path_params
        .iter()
        .fold(spec.path.to_owned(), |path, name| {
            let value = match *name {
                "sha256" => &digest,
                "operation" => id,
                "invite" => &invite,
                "node" => "attic",
                "key" => &key,
                _ => "some",
            };
            path.replace(&format!("{{{name}}}"), value)
        });
    let body = match spec.id {
        "vm.create" => json!({ "name": "web", "spec": {} }),
        "placement.plan" => json!({ "spec": {} }),
        _ => Value::Null,
    };
    request(spec.method.key().parse().unwrap(), &path, &body)
}

fn code(body: &Value) -> Option<ProblemCode> {
    let problem = serde_json::from_value::<Problem>(body.clone()).ok()?;
    Some(problem.code)
}

/// Operations that need no caller. The last two bring a proof of another kind, which nothing
/// checks yet, so they must not work at all.
fn without_caller(spec: &OpSpec) -> Option<StatusCode> {
    match spec.auth {
        AuthKind::Public => Some(StatusCode::OK),
        AuthKind::Invite | AuthKind::Authority => Some(StatusCode::NOT_IMPLEMENTED),
        AuthKind::LocalAdmin | AuthKind::Principal => None,
    }
}

#[tokio::test]
async fn nobody_gets_in_without_an_identity() {
    let node = node().await;
    for spec in OPS {
        let expected = without_caller(spec);
        for (peer, refused) in [
            (PeerIdentity::Memory, StatusCode::UNAUTHORIZED),
            (stranger(), StatusCode::FORBIDDEN),
        ] {
            let (status, body) = node.send(peer, call(spec)).await;
            assert_eq!(status, expected.unwrap_or(refused), "{}: {body}", spec.id);
        }
    }
    let asked = OPS.iter().filter(|spec| without_caller(spec).is_none());
    let refused = node.audit().await;
    let refused = refused
        .iter()
        .filter(|record| matches!(record.verdict, Verdict::Unauthenticated { .. }));
    assert_eq!(refused.count(), 2 * asked.count());
}

#[tokio::test]
async fn a_signature_of_somebody_unknown_is_worth_less_than_none() {
    let node = node().await;
    let fleet = node.deps.late.fleet().unwrap().roster().fleet_id();
    let key = Arc::new(SoftwareKey::generate(&mut rand::rng()));
    let signer = RequestSigner::device(fleet, key);
    for spec in OPS.iter().filter(|spec| without_caller(spec).is_none()) {
        let mut signed = call(spec);
        let target = RequestTarget::Node(node.deps.node.id);
        let scope = ProofScope::new(target, BodyDigest::Empty);
        signer.sign(&mut signed, scope).unwrap();
        // The local administrator who presents it is not believed either.
        let (status, body) = node.send(admin(), signed).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{}: {body}", spec.id);
    }
    let mut garbage = call(OPS[2]);
    let headers = garbage.headers_mut();
    headers.insert(PROOF_HEADER, "garbage".parse().unwrap());
    let (status, _) = node.send(admin(), garbage).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// What the skeleton answers. Whoever adds a handler moves its operation up here.
fn for_admin(spec: &OpSpec) -> StatusCode {
    if let Some(status) = without_caller(spec) {
        return status;
    }
    if spec.node_only || spec.target == TargetKind::Workload {
        return StatusCode::FORBIDDEN;
    }
    match spec.id {
        "vm.create" => StatusCode::ACCEPTED,
        "whoami.get" | "access.effective" | "fleet.get" | "roster.get" | "audit.list"
        | "vm.list" | "operation.list" | "placement.plan" => StatusCode::OK,
        // There is no such object.
        id if spec.path_params.contains(&"vm") || matches!(id, "operation.get") => {
            StatusCode::NOT_FOUND
        }
        id if id.starts_with("grant.") && !spec.path_params.is_empty() => StatusCode::NOT_FOUND,
        _ => StatusCode::NOT_IMPLEMENTED,
    }
}

#[tokio::test]
async fn the_administrator_reaches_every_operation() {
    let node = node().await;
    for spec in OPS {
        let (status, body) = node.send(admin(), call(spec)).await;
        assert_eq!(status, for_admin(spec), "{}: {body}", spec.id);
        if status.is_success() && spec.reply == PayloadKind::Json {
            assert!(!body.is_null(), "{}", spec.id);
        }
        if status == StatusCode::NOT_IMPLEMENTED {
            assert_eq!(
                code(&body),
                Some(ProblemCode::NotImplemented),
                "{}",
                spec.id
            );
        }
    }
}

#[tokio::test]
async fn a_change_is_in_the_audit_log() {
    let node = node().await;
    let create = OPS.iter().find(|spec| spec.id == "vm.create").unwrap();
    let (status, _) = node.send(admin(), call(create)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let log = node.audit().await;
    let record = log.iter().find(|record| record.op == "vm.create").unwrap();
    assert!(matches!(record.verdict, Verdict::Allow { .. }));
    assert_eq!(record.target, "/projects/default");
    assert!(record.principal.is_some());
}

#[tokio::test]
async fn broken_requests_are_refused() {
    let node = node().await;
    let long = json!({ "name": "x".repeat(2 << 20) });
    for (request, expected) in [
        (
            request(Method::POST, "/v1/vms", &json!({ "name": "web" })),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(Method::GET, "/v1/vms?colour=red", &Value::Null),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(Method::GET, "/v1/vms", &json!({})),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(Method::POST, "/v1/vms", &long),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            request(Method::PUT, "/v1/vms", &Value::Null),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            request(Method::GET, "/v2/vms", &Value::Null),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let what = format!("{} {}", request.method(), request.uri());
        let (status, body) = node.send(admin(), request).await;
        assert_eq!(status, expected, "{what}: {body}");
        assert!(code(&body).is_some(), "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_hangs_up_leaves_no_vm_locked() {
    let node = node().await;
    for attempt in 0..60 {
        let body = json!({ "name": format!("vm{attempt}"), "spec": { "memory": { "mib": 128 } } });
        let create = node.send(admin(), request(Method::POST, "/v1/vms", &body));
        let patience = Duration::from_micros(attempt * 100);
        let _ = tokio::time::timeout(patience, create).await;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let list = request(Method::GET, "/v1/vms", &Value::Null);
        let (status, body) = node.send(admin(), list).await;
        assert_eq!(status, StatusCode::OK);
        let list: List<Vm> = serde_json::from_value(body).unwrap();
        let busy = list.items.iter().filter(|vm| vm.status.lock.is_some());
        let busy = busy.count();
        if busy == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "{busy} VMs are still locked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
