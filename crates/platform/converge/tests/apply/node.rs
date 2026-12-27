//! A node in memory. It stores what it is given by the rules of the API, and checks access policy
//! with the code that a real node has.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use roost_api::{
    AgentStatus, BackupKeySpec, ImageSpec, ImportQuery, NodeSettings, NodeSpec, Problem,
    ProblemCode, PutQuery, RelaySpec, StoragePoolSpec, VolumeSpec,
};
use roost_auth::{
    AclSpec, Creator, DeviceSpec, FleetSettings, GrantResolved, GrantSpec, GroupSpec, NodeFacts,
    Policy, PolicyKind, PolicyObject, PolicySpec, Principal, ProjectSpec, RoleSpec, SignerId,
    SoftwareKey, TokenSpec, UserSpec, manager_meant,
};
use roost_client::{Client, ConnectOptions, Context, KeyKind, KeyRef, RequestSigner};
use roost_fleet_core::NodeAddr;
use roost_spec::VmSpec;
use roost_transport::{MemoryTransport, ServerLimits, serve};
use roost_types::{
    FleetId, Labels, Manager, Name, NodeId, ObjectId, Sha256, UnixMillis, VmId, VolumeId,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time::Instant;

pub fn name(name: &str) -> Name {
    name.parse().unwrap()
}

pub fn id(n: u8) -> NodeId {
    NodeId::new([n; 16])
}

fn address(n: u8) -> NodeAddr {
    NodeAddr {
        node: id(n),
        transport_key: [n; 32],
        direct: Vec::new(),
        relays: Vec::new(),
    }
}

fn options(manager: &str) -> ConnectOptions {
    ConnectOptions {
        manager: Some(manager.parse().unwrap()),
        ..ConnectOptions::default()
    }
}

/// The manager that a request to node 1 means, asked there by root.
fn meant(manager: &str, path: &str) -> Manager {
    let path = path.strip_suffix("/content").unwrap_or(path);
    let (collection, own) = split(path);
    let of_node = ["/v1/vms", "/v1/images", "/v1/volumes", "/v1/storage-pools"];
    let is_shared = !of_node.contains(&path)
        && !of_node.contains(&collection)
        && (collection == "/v1/fleet" || own != "settings");
    let root = Principal::LocalAdmin {
        node: id(1),
        uid: 0,
        manifest: None,
    };
    manager_meant(manager.parse().unwrap(), &root, is_shared).unwrap()
}

type Reply = Result<(u16, Value), Problem>;
type Meanwhile = Box<dyn FnOnce(&mut State) + Send>;

#[derive(Default)]
pub struct State {
    /// By path. For the kinds with a project, that is always the default one.
    pub objects: BTreeMap<String, Value>,
    pub revoked: BTreeSet<SignerId>,
    pub uploads: BTreeMap<Sha256, usize>,
    /// `<method> <path>` and the refusal it gets.
    pub refuse: BTreeMap<String, Problem>,
    /// Refuses this many requests before it answers again.
    pub busy: u32,
    /// Objects that a node of the fleet holds which does not answer.
    pub down: BTreeSet<String>,
    /// The reply to the next request with this method and path gets lost.
    pub lose: Option<String>,
    /// What somebody else does right before the next request with this method and path.
    pub meanwhile: Option<(String, Meanwhile)>,
    pub failing_operations: bool,
    pub operations_take: Duration,
    /// When the last one ends.
    ends: Option<Instant>,
    pub tombstones: Vec<Value>,
    pub home: Option<NodeId>,
    /// Whether the client is a person, and not the service that applies the node's own manifest.
    pub is_person: bool,
    /// The body of the last PUT of each path, dry runs included.
    pub puts: BTreeMap<String, Value>,
    log: Vec<(String, bool)>,
    writes: u64,
    vms: u8,
}

#[derive(Clone, Default)]
pub struct Node {
    pub transport: MemoryTransport,
    state: Arc<Mutex<State>>,
}

impl Node {
    pub fn start() -> Self {
        let node = Self::default();
        let listener = node.transport.listen(id(1));
        let state = node.state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(state.clone(), request));
            let never = std::future::pending();
            serve(&*listener, service, ServerLimits::default(), never).await;
        });
        node
    }

    /// As over the node's own socket.
    pub fn client(&self, manager: &str) -> Client {
        let dialer = Arc::new(self.transport.clone());
        Client::with_channel(dialer, address(1), options(manager))
    }

    /// As from a device that knows this node and another one, which does not answer.
    pub fn fleet_client(&self, manager: &str, node: Option<NodeId>) -> Client {
        const FLEET: FleetId = FleetId::new([9; 16]);
        let key = Arc::new(SoftwareKey::from_secret(&[200; 32]).unwrap());
        let context = Context {
            name: name("test"),
            fleet: FLEET,
            signer: KeyRef {
                kind: KeyKind::Device,
                file: "/nonexistent".into(),
            },
            user: name("ana"),
            nodes: vec![address(1), address(2)],
            relays: Vec::new(),
            authorities: Vec::new(),
            home: None,
            members: Vec::new(),
        };
        let options = ConnectOptions {
            node,
            ..options(manager)
        };
        let dialer = Arc::new(self.transport.clone());
        Client::with_dialer(dialer, RequestSigner::device(FLEET, key), context, options)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Every request since the last call that could have changed something, dry runs left out.
    pub fn writes(&self) -> Vec<String> {
        let log = std::mem::take(&mut self.state().log);
        log.into_iter()
            .filter_map(|(request, write)| write.then_some(request))
            .collect()
    }

    pub fn spec(&self, path: &str) -> Value {
        self.state().objects[path]["spec"].clone()
    }

    pub fn manager(&self, path: &str) -> Value {
        self.state().objects[path]["metadata"]["managedBy"].clone()
    }

    pub fn id(&self, path: &str) -> String {
        let id = &self.state().objects[path]["metadata"]["id"];
        id.as_str().unwrap().to_owned()
    }

    pub fn has(&self, path: &str) -> bool {
        self.state().objects.contains_key(path)
    }

    /// Puts an object there as if somebody had made it before.
    pub fn insert(&self, path: &str, manager: Option<&str>, spec: Value) {
        let mut state = self.state();
        let body = json!({ "spec": spec });
        let manager = manager.map(|manager| meant(manager, path));
        let object = state.object(path, &body, manager);
        state.objects.insert(path.to_owned(), object);
    }

    /// Puts an object there that this manager made in an earlier project of the same name. Its name
    /// means the one of today, so only its id leads to it.
    pub fn leave_behind(&self, collection: &str, called: &str, spec: Value) -> String {
        let path = format!("{collection}/old-{called}");
        self.insert(&path, Some("nix"), spec);
        self.edit(&path, |object| {
            object["metadata"]["name"] = json!(called);
            object["metadata"]["projectId"] = json!(ObjectId::new([1; 16]));
        });
        path
    }

    /// Changes an object as if something had happened to it.
    pub fn edit(&self, path: &str, change: impl FnOnce(&mut Value)) {
        change(self.state().objects.get_mut(path).unwrap());
    }
}

struct Call {
    method: Method,
    path: String,
    query: String,
    manager: Option<Manager>,
    if_match: Option<String>,
    body: Bytes,
}

impl Call {
    fn query<T: DeserializeOwned>(&self) -> T {
        serde_urlencoded::from_str(&self.query).unwrap()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// An error hangs up.
async fn handle(
    state: Arc<Mutex<State>>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::io::Error> {
    let (head, body) = request.into_parts();
    let header = |name: &str| {
        let value = head.headers.get(name)?;
        Some(value.to_str().unwrap().trim_matches('"').to_owned())
    };
    let call = Call {
        path: head.uri.path().to_owned(),
        query: head.uri.query().unwrap_or_default().to_owned(),
        manager: header("roost-manager").map(|manager| meant(&manager, head.uri.path())),
        if_match: header("if-match"),
        body: body.collect().await.unwrap().to_bytes(),
        method: head.method,
    };
    let (status, body) = {
        let mut state = state.lock().unwrap();
        let reply = state.reply(&call);
        let request = format!("{} {}", call.method, call.path);
        if state.lose.take_if(|lose| *lose == request).is_some() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        reply.unwrap_or_else(|problem| (problem.status, json!(problem)))
    };
    let body = if body.is_null() {
        Bytes::new()
    } else {
        body.to_string().into()
    };
    let mut reply = Response::new(Full::new(body));
    *reply.status_mut() = StatusCode::from_u16(status).unwrap();
    Ok(reply)
}

fn refuse(code: ProblemCode, detail: impl Into<String>) -> Problem {
    Problem::new(code, detail)
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap()
}

const COLLECTIONS: &[(&str, &str)] = &[
    ("/v1/vms", "vm"),
    ("/v1/images", "image"),
    ("/v1/volumes", "volume"),
    ("/v1/storage-pools", "storagePool"),
    ("/v1/nodes", "node"),
    ("/v1/access/projects", "project"),
    ("/v1/access/users", "user"),
    ("/v1/access/groups", "group"),
    ("/v1/access/roles", "role"),
    ("/v1/access/acl", "aclEntry"),
    ("/v1/access/grants", "grant"),
    ("/v1/access/tokens", "token"),
    ("/v1/access/devices", "device"),
    ("/v1/fleet/relays", "relay"),
    ("/v1/backup-keys", "backupKey"),
];

impl State {
    fn reply(&mut self, call: &Call) -> Reply {
        let request = format!("{} {}", call.method, call.path);
        let reads = call.method == Method::GET
            || call.query.contains("dryRun=true")
            || call.path == "/v1/placement/plan";
        if self.busy > 0 {
            self.busy -= 1;
            return Err(refuse(ProblemCode::RateLimited, "too fast"));
        }
        if let Some((_, change)) = self.meanwhile.take_if(|(at, _)| *at == request) {
            change(self);
        }
        self.log.push((request.clone(), !reads));
        if let Some(problem) = self.refuse.get(&request) {
            return Err(problem.clone());
        }
        if self.down.contains(&call.path) {
            return Err(refuse(ProblemCode::HostUnreachable, "attic is down"));
        }
        let path = call.path.as_str();
        let collection = COLLECTIONS.iter().find(|(prefix, _)| *prefix == path);
        match (call.method.as_str(), path) {
            ("GET", "/v1/fleet") => Ok((200, self.fleet())),
            ("GET", "/v1/whoami") => {
                let service = Principal::Service {
                    name: call.manager.clone().unwrap().name,
                    node: id(1),
                };
                let person = Principal::LocalAdmin {
                    node: id(1),
                    uid: 1000,
                    manifest: None,
                };
                let principal = if self.is_person { person } else { service };
                Ok((200, json!({ "principal": principal, "node": id(1) })))
            }
            ("GET", "/v1/fleet/roster") => {
                let mut page = self.head();
                // Nobody reads the genesis here.
                page["genesis"] = self.tombstones.first().cloned().unwrap_or(json!(null));
                page["changes"] = json!([]);
                page["tombstones"] = json!(self.tombstones);
                Ok((200, page))
            }
            ("POST", "/v1/fleet/roster") => {
                self.tombstones.push(call.json()["tombstone"].clone());
                Ok((200, self.head()))
            }
            ("GET", _) if path.starts_with("/v1/operations/") => Ok((200, self.operation(None))),
            ("GET", _) if collection.is_some() => {
                let objects = self.objects.iter();
                let items: Vec<_> = objects
                    .filter_map(|(at, object)| (split(at).0 == path).then_some(object))
                    .collect();
                Ok((200, json!({ "items": items })))
            }
            ("GET", _) => self.get(path).map(|object| (200, object)),
            ("PUT", _) => self.put(call),
            ("DELETE", _) => self.delete(call),
            ("POST", "/v1/placement/plan") => Ok((200, self.plan(&call.json()))),
            ("POST", "/v1/vms") => self.create(call),
            ("POST", _) if path.ends_with("/restart") => {
                let vm = path.strip_suffix("/restart").unwrap();
                self.get(vm)?;
                let object = self.objects.get_mut(vm).unwrap();
                object["status"]["pendingRestart"] = json!([]);
                Ok((202, self.operation(Some("restart"))))
            }
            ("POST", _) if path.ends_with("/content") => self.import(call),
            ("POST", _) if path.ends_with("/revoke") => {
                let key = path.strip_suffix("/revoke").unwrap();
                let key: SignerId = split(key).1.parse().unwrap();
                let changed = if reads {
                    !self.revoked.contains(&key)
                } else {
                    self.revoked.insert(key)
                };
                Ok((200, json!({ "changed": changed, "object": { "key": key } })))
            }
            _ => panic!("unexpected request {request}"),
        }
    }

    fn head(&self) -> Value {
        json!({ "epoch": 1, "seq": 1, "head": roost_types::Blake3::of(b"") })
    }

    fn fleet(&self) -> Value {
        let mut fleet = self.head();
        fleet["id"] = json!(FleetId::new([9; 16]));
        fleet["node"] = json!(id(1));
        fleet["home"] = json!(self.home.unwrap_or(id(1)));
        fleet["claimed"] = json!(true);
        fleet["authorities"] = json!([]);
        fleet
    }

    fn operation(&mut self, begun: Option<&str>) -> Value {
        if begun.is_some() {
            self.ends = Some(Instant::now() + self.operations_take);
        }
        let runs = begun.is_some() || self.ends.is_some_and(|ends| Instant::now() < ends);
        let failed = !runs && self.failing_operations;
        json!({
            "id": roost_types::OperationId::new(UnixMillis(0), [1; 10]),
            "node": id(1),
            "vm": null,
            "kind": begun.unwrap_or("create"),
            "state": match () {
                () if runs => "running",
                () if failed => "failed",
                () => "succeeded",
            },
            "error": failed.then(|| refuse(ProblemCode::Internal, "no luck")),
            "steps": [],
            "createdAt": 0,
            "finishedAt": null,
        })
    }

    fn get(&self, path: &str) -> Result<Value, Problem> {
        let object = self.objects.get(path).cloned();
        object.ok_or_else(|| refuse(ProblemCode::NotFound, path))
    }

    fn put(&mut self, call: &Call) -> Reply {
        let PutQuery {
            project,
            dry_run,
            force,
            adopt,
            release,
        } = call.query();
        assert!(!force, "the converger never takes over what is not its own");
        let path = &call.path;
        self.puts.insert(path.clone(), call.json());
        let (collection, _) = split(path);
        let has_project = matches!(collection, "/v1/vms" | "/v1/volumes");
        assert_eq!(project, has_project.then(Name::default_project), "{path}");

        let old = self.objects.get(path).cloned();
        if let Some(old) = &old {
            let version = old["metadata"]["resourceVersion"].as_str().unwrap();
            if call.if_match.as_ref().is_some_and(|asked| asked != version) {
                return Err(refuse(ProblemCode::PreconditionFailed, path));
            }
            match old["metadata"]["managedBy"].as_str() {
                None if !adopt => return Err(refuse(ProblemCode::ExistsUnmanaged, path)),
                Some(manager) if manager.parse().ok() != call.manager => {
                    return Err(refuse(ProblemCode::ManagedByOther, manager));
                }
                _ => {}
            }
        } else if call.if_match.is_some() {
            return Err(refuse(ProblemCode::PreconditionFailed, path));
        } else if matches!(collection, "/v1/vms" | "/v1/nodes") {
            return Err(refuse(ProblemCode::NotFound, path));
        }

        let manager = call.manager.clone().filter(|_| !release);
        let mut object = self.object(path, &call.json(), manager);
        self.check(collection, &object)?;
        let part = |object: &Value| {
            let (metadata, spec) = (&object["metadata"], &object["spec"]);
            json!([metadata["labels"], metadata["managedBy"], spec])
        };
        let changed = old.as_ref().is_none_or(|old| part(old) != part(&object));
        if let Some(old) = old {
            object["status"] = old["status"].clone();
            object["metadata"]["id"] = old["metadata"]["id"].clone();
            if !changed {
                object = old;
            } else if collection == "/v1/vms" && old["spec"]["cpu"] != object["spec"]["cpu"] {
                object["status"]["pendingRestart"] = json!(["cpu"]);
            }
        }
        if !dry_run {
            if collection == "/v1/images" {
                object["status"] = status("image", &object["spec"]);
                let sha256: Sha256 =
                    serde_json::from_value(object["spec"]["sha256"].clone()).unwrap();
                if object["spec"]["url"].is_null() && !self.uploads.contains_key(&sha256) {
                    object["status"]["state"] = failed("was not uploaded");
                }
            }
            self.objects.insert(path.clone(), object.clone());
        }
        Ok((200, json!({ "changed": changed, "object": object })))
    }

    fn delete(&mut self, call: &Call) -> Reply {
        let object = self.get(&call.path)?;
        let version = object["metadata"]["resourceVersion"].as_str().unwrap();
        if call.if_match.as_ref().is_some_and(|asked| asked != version) {
            return Err(refuse(ProblemCode::PreconditionFailed, &call.path));
        }
        let manager = call.manager.as_ref().unwrap();
        assert_eq!(object["metadata"]["managedBy"], json!(manager));
        let collection = split(&call.path).0;
        let dry_run = call.query.contains("dryRun=true");
        if collection.starts_with("/v1/access/") {
            let (object, _) = self.policy(collection, &object)?;
            let mut policy = self.whole_policy()?;
            let checked = policy.check_delete(object.kind, &object.name);
            checked.map_err(|error| refuse(ProblemCode::Unprocessable, error.to_string()))?;
            if !dry_run {
                policy.delete(object.kind, &object.name);
                self.follow(&policy)?;
            }
            return Ok((200, Value::Null));
        }
        if dry_run {
            return Ok((200, Value::Null));
        }
        match collection {
            "/v1/vms" => {
                if call.query.contains("keepVolumes=true") {
                    let root = format!("/v1/volumes/{}-root", split(&call.path).1);
                    let volume = self.object(&root, &json!({ "spec": { "size": 8 } }), None);
                    self.objects.insert(root, volume);
                }
                self.objects.remove(&call.path);
                Ok((202, self.operation(Some("delete"))))
            }
            _ => {
                self.objects.remove(&call.path);
                Ok((200, Value::Null))
            }
        }
    }

    fn plan(&self, body: &Value) -> Value {
        let mut pins = serde_json::Map::new();
        for disk in body["spec"]["disks"].as_object().into_iter().flatten() {
            if let Some(image) = disk.1["source"]["image"].as_str() {
                let object = &self.objects[&format!("/v1/images/{image}")];
                pins.insert(image.into(), object["spec"]["sha256"].clone());
            }
        }
        let node = json!({
            "node": id(1), "name": "attic", "total": 1,
            "headroom": 1, "cached": 1, "near": 1, "history": 1, "wishes": 1,
        });
        json!({ "decision": { "chosen": [node], "rejected": [] }, "pins": pins })
    }

    fn create(&mut self, call: &Call) -> Reply {
        let body = call.json();
        let path = format!("/v1/vms/{}", body["name"].as_str().unwrap());
        if self.objects.contains_key(&path) {
            return Err(refuse(ProblemCode::AlreadyExists, path));
        }
        let vm = self.object(&path, &body, call.manager.clone());
        self.objects.insert(path, vm.clone());
        let operation = self.operation(Some("create"));
        Ok((202, json!({ "vm": vm, "operation": operation })))
    }

    fn import(&mut self, call: &Call) -> Reply {
        let query: ImportQuery = call.query();
        let sha256 = query.sha256.unwrap();
        assert_eq!(sha256, Sha256::of(&call.body));
        let path = call.path.strip_suffix("/content").unwrap();
        if let Some(old) = self.objects.get(path) {
            let ours = old["metadata"]["managedBy"] == json!(call.manager);
            if !ours && !query.adopt {
                return Err(refuse(ProblemCode::ExistsUnmanaged, path));
            }
        }
        self.uploads.insert(sha256, call.body.len());
        let spec = json!({
            "url": null, "sha256": sha256, "format": query.format,
            "arch": query.arch, "storage": query.storage,
        });
        let object = self.object(path, &json!({ "spec": spec }), call.manager.clone());
        self.objects.insert(path.to_owned(), object.clone());
        Ok((201, object))
    }

    /// What a request makes of an object, stored or not.
    fn object(&mut self, path: &str, body: &Value, manager: Option<Manager>) -> Value {
        self.writes += 1;
        let (collection, own) = split(path);
        let kind = COLLECTIONS.iter().find(|(prefix, _)| *prefix == collection);
        let kind = match own {
            "settings" if collection == "/v1/fleet" => "fleetSettings",
            "settings" => "nodeSettings",
            _ => kind.unwrap().1,
        };
        let project = matches!(kind, "vm" | "volume").then_some("default");
        let mut metadata = json!({
            "id": own,
            "name": own,
            "project": project,
            "labels": body.get("labels").cloned().unwrap_or(json!({})),
            "generation": self.writes,
            "resourceVersion": self.writes.to_string(),
            "managedBy": manager,
            "createdAt": 0,
            "owner": null,
        });
        if kind == "vm" {
            self.vms += 1;
            metadata["id"] = json!(VmId::new(UnixMillis(0), [self.vms; 10]));
        }
        if kind == "volume" {
            static VOLUMES: AtomicU8 = AtomicU8::new(0);
            let number = VOLUMES.fetch_add(1, Ordering::Relaxed);
            metadata["id"] = json!(VolumeId::new(UnixMillis(0), [number; 10]));
        }
        let spec = normal(kind, &body["spec"]);
        let status = status(kind, &spec);
        json!({ "kind": kind, "metadata": metadata, "spec": spec, "status": status })
    }

    /// Whether everything that an object of the access policy refers to is there.
    fn check(&self, collection: &str, object: &Value) -> Result<(), Problem> {
        if collection == "/v1/vms" {
            for (_, disk) in object["spec"]["disks"].as_object().into_iter().flatten() {
                for (kind, collection) in [("image", "images"), ("volume", "volumes")] {
                    if let Some(name) = disk["source"][kind].as_str() {
                        self.get(&format!("/v1/{collection}/{name}"))?;
                    }
                }
            }
        }
        if !collection.starts_with("/v1/access/") {
            return Ok(());
        }
        let nodes = self.objects.keys().filter(|at| split(at).0 == "/v1/nodes");
        let nodes = nodes.map(|at| NodeFacts {
            id: id(1),
            name: name(split(at).1),
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
        });
        let nodes = nodes.map(|node| (node.id, node)).collect();
        let (object, spec) = self.policy(collection, object)?;
        let checked = self.whole_policy()?.check(&object.name, &spec, &nodes);
        checked.map_err(|error| refuse(ProblemCode::Unprocessable, error.to_string()))
    }

    fn whole_policy(&self) -> Result<Policy, Problem> {
        let mut policy = Policy::default();
        for (at, stored) in &self.objects {
            if split(at).0.starts_with("/v1/access/") {
                let (object, spec) = self.policy(split(at).0, stored)?;
                policy.put(&object, spec, ObjectId::DRAFT, UnixMillis(0));
                let revoked = stored["status"]["revoked"] == true;
                if let Some(device) = policy.devices.get_mut(&object.name) {
                    device.revoked |= revoked && object.kind == PolicyKind::Device;
                }
                if let Some(token) = policy.tokens.get_mut(&object.name) {
                    token.revoked |= revoked && object.kind == PolicyKind::Token;
                }
            }
        }
        Ok(policy)
    }

    /// Takes over what a deletion did to other objects.
    fn follow(&mut self, policy: &Policy) -> Result<(), Problem> {
        for (at, mut stored) in self.objects.clone() {
            if !split(&at).0.starts_with("/v1/access/") {
                continue;
            }
            let (object, _) = self.policy(split(&at).0, &stored)?;
            if !policy.contains(object.kind, &object.name) {
                self.objects.remove(&at);
                continue;
            }
            match object.kind {
                PolicyKind::Device => {
                    stored["status"]["revoked"] = json!(policy.devices[&object.name].revoked);
                }
                PolicyKind::Token => {
                    stored["status"]["revoked"] = json!(policy.tokens[&object.name].revoked);
                }
                _ => {}
            }
            self.objects.insert(at, stored);
        }
        Ok(())
    }

    fn policy(
        &self,
        collection: &str,
        object: &Value,
    ) -> Result<(PolicyObject, PolicySpec), Problem> {
        fn read<T: DeserializeOwned>(spec: &Value) -> T {
            serde_json::from_value(spec.clone()).unwrap()
        }
        let spec = &object["spec"];
        let spec = match split(collection).1 {
            "projects" => PolicySpec::Project(read(spec)),
            "users" => PolicySpec::User(read(spec)),
            "groups" => PolicySpec::Group(read(spec)),
            "roles" => PolicySpec::Role(read(spec)),
            "acl" => PolicySpec::Acl(read(spec)),
            "tokens" => PolicySpec::Token(read(spec)),
            "devices" => PolicySpec::Device(read(spec)),
            _ => {
                for vm in spec["bind"].as_array().into_iter().flatten() {
                    self.get(&format!("/v1/vms/{}", vm.as_str().unwrap()))
                        .map_err(|_| refuse(ProblemCode::Unprocessable, "no such VM"))?;
                }
                PolicySpec::Grant {
                    spec: read(spec),
                    resolved: GrantResolved {
                        creator: Creator::LocalAdmin {
                            node: id(1),
                            uid: 0,
                        },
                        bound: BTreeMap::new(),
                        images: BTreeMap::new(),
                    },
                }
            }
        };
        let own = name(object["metadata"]["name"].as_str().unwrap());
        let object = PolicyObject::new(own, Labels::default(), None, &spec).unwrap();
        Ok((object, spec))
    }
}

/// With every default filled in.
fn normal(kind: &str, spec: &Value) -> Value {
    fn through<S: DeserializeOwned + Serialize>(spec: &Value) -> Value {
        json!(serde_json::from_value::<S>(spec.clone()).unwrap())
    }
    match kind {
        "vm" => through::<VmSpec>(spec),
        "image" => through::<ImageSpec>(spec),
        "volume" => through::<VolumeSpec>(spec),
        "storagePool" => through::<StoragePoolSpec>(spec),
        "node" => through::<NodeSpec>(spec),
        "nodeSettings" => through::<NodeSettings>(spec),
        "fleetSettings" => through::<FleetSettings>(spec),
        "project" => through::<ProjectSpec>(spec),
        "user" => through::<UserSpec>(spec),
        "group" => through::<GroupSpec>(spec),
        "role" => through::<RoleSpec>(spec),
        "aclEntry" => through::<AclSpec>(spec),
        "grant" => through::<GrantSpec>(spec),
        "token" => through::<TokenSpec>(spec),
        "device" => through::<DeviceSpec>(spec),
        "relay" => through::<RelaySpec>(spec),
        "backupKey" => through::<BackupKeySpec>(spec),
        _ => panic!("unexpected kind {kind}"),
    }
}

pub fn failed(reason: &str) -> Value {
    json!({ "failed": { "reason": reason } })
}

fn status(kind: &str, spec: &Value) -> Value {
    let capacity = json!({ "vcpus": 4, "memory": 8192, "disk": 100 });
    match kind {
        "vm" => json!({
            "phase": "running", "desiredPower": "running",
            "node": { "id": id(1), "name": "attic" },
            "observedGeneration": 1, "incarnation": null, "lastStop": null,
            "agent": AgentStatus::default(), "forwards": [], "pendingRestart": [],
            "expiresAt": null, "lock": null, "conditions": [], "missing": [],
            "userDataDigest": null, "abi": null,
        }),
        "image" => json!({
            "state": "ready", "node": id(1), "size": 1, "virtualSize": 1,
            "importedAt": 0, "usedBy": [],
        }),
        "volume" => json!({
            "id": roost_types::VolumeId::new(UnixMillis(0), [1; 10]),
            "node": id(1), "attachedTo": null, "allocated": 0,
        }),
        "storagePool" => json!({ "node": id(1), "total": 0, "used": 0, "free": 0 }),
        "node" => json!({
            "id": id(1), "home": true, "online": true, "arch": "x86_64", "kernel": "6.18",
            "version": "0.1.0", "capacity": capacity, "free": capacity, "cpu": null,
            "virtualMachine": null, "offers": [],
            "isolation": "user", "guestReach": [], "outdated": false, "hostConfig": null,
            "os": null, "path": null, "lastSeen": null,
        }),
        "role" => json!({ "builtin": false }),
        "token" => {
            let token: TokenSpec = serde_json::from_value(spec.clone()).unwrap();
            json!({ "id": token.id(), "revoked": false })
        }
        "device" => {
            let device: DeviceSpec = serde_json::from_value(spec.clone()).unwrap();
            json!({ "id": device.id(), "revoked": false })
        }
        "grant" => json!({
            "creator": "nix", "bound": [], "images": {},
            "usage": { "vms": 0, "vcpus": 0, "memory": 0, "disk": 0 },
        }),
        _ => json!({}),
    }
}
