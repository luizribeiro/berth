//! Who may do what, on two real nodes of one fleet. Every rule is tried on the home node, on the
//! other one, through lists that ask both, through placement and through requests that one node
//! passes on to another.
//! fixtures: roost-bundle
#![allow(clippy::unwrap_used)]

use std::{
    io,
    net::{Ipv4Addr, UdpSocket},
    time::Duration,
};

use roost_api::{
    AuditQuery, AuditRecord, ConsoleQuery, CreateVm, DeleteQuery, DeleteVmQuery, EffectiveQuery,
    EventQuery, ImagePath, ImportQuery, ListQuery, LocateRequest, NamePath, NoBody, NoPath,
    NoQuery, PowerQuery, PutQuery, PutRequest, Verdict, Vm, VmPath, ops,
};
use roost_auth::{Principal, Privilege, TokenRole, TokenSpec};
use roost_client::{Client, ClientError, StreamError, Upload};
use roost_e2e::{Instance, InstanceOptions, Member, Target};
use roost_transport::DialError;
use roost_types::{ImageFormat, Name, NodeId, OperationId, VmId, VmRef};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

/// How long a node may take to hear of a change. The design says that a stream is checked every
/// five seconds.
const NEWS: Duration = Duration::from_secs(30);

#[tokio::test]
#[ignore = "e2e; shows fleet.transport roster.get on fake-x86_64"]
async fn a_taken_udp_port_is_replaced_in_the_roster() -> anyhow::Result<()> {
    let taken = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let taken_addr = taken.local_addr()?;
    let options = InstanceOptions {
        target: Target::Fake,
        listen: true,
        ..Default::default()
    };
    let mut attempts = 0;
    let node = Instance::start_with_port(options, "", || {
        attempts += 1;
        if attempts == 1 {
            Ok(taken_addr.port())
        } else {
            Ok(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?
                .local_addr()?
                .port())
        }
    })
    .await?;
    assert!(attempts > 1);

    let roster = node.client().await?.roster().await?;
    let own = roster
        .node(&roster.home())
        .expect("the node is in its fleet");
    assert_eq!(own.addrs.len(), 1);
    assert_ne!(own.addrs[0], taken_addr);
    let bind = UdpSocket::bind(own.addrs[0]).expect_err("the daemon has bound the roster's port");
    assert_eq!(bind.kind(), io::ErrorKind::AddrInUse);
    Ok(())
}

struct Fleet {
    home: Instance,
    attic: Instance,
    nodes: [NodeId; 2],
    alice: Member,
}

/// Everybody has a key of their own and comes in over the network.
impl Fleet {
    async fn new() -> Self {
        let node = async |name: &str| {
            let options = InstanceOptions {
                target: Target::Fake,
                listen: true,
                node_name: Some(name.into()),
                ..InstanceOptions::default()
            };
            Instance::start(options).await.unwrap()
        };
        let (home, attic) = (node("home").await, node("attic").await);
        home.add_user("alice", Some("admin")).await.unwrap();
        let there = home.add_node(&attic).await.unwrap();
        let alice = home.add_device("alice", "laptop", None).await.unwrap();
        let client = home.client().await.unwrap();
        let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
        let here = fleet.await.unwrap().node;
        let fleet = Self {
            home,
            attic,
            nodes: [here, there],
            alice,
        };
        for project in ["lab", "yard"] {
            fleet.put("projects", project, json!({})).await.unwrap();
        }
        fleet
    }

    /// Somebody new, with a role at each of these paths.
    async fn member(&self, user: &str, roles: &[(&str, &str)]) -> Member {
        self.home.add_user(user, None).await.unwrap();
        for (n, (path, role)) in roles.iter().enumerate() {
            let spec = json!({ "path": path, "subject": { "user": user }, "role": role });
            let name = format!("{user}-{n}");
            self.put("acl", &name, spec).await.unwrap();
        }
        let device = format!("{user}-device");
        let member = self.home.add_device(user, &device, None).await.unwrap();
        self.in_step().await;
        member
    }

    async fn put(&self, kind: &str, name: &str, spec: Value) -> Result<(), ClientError> {
        put(&self.alice.client(None).await.unwrap(), kind, name, spec).await
    }

    /// Waits until the other node has heard of every change so far. A key and its roles are two.
    async fn in_step(&self) {
        let seq = async |node: &Instance| {
            let client = node.client().await.unwrap();
            let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
            fleet.await.unwrap().seq
        };
        let latest = seq(&self.home).await;
        let deadline = Instant::now() + NEWS;
        while seq(&self.attic).await < latest {
            assert!(Instant::now() < deadline, "the other node stays behind");
            sleep(Duration::from_millis(50)).await;
        }
    }

    /// The same person at each entrance.
    async fn entrances(&self, member: &Member) -> [Client; 2] {
        self.in_step().await;
        let [here, there] = self.nodes;
        [
            member.client(Some(here)).await.unwrap(),
            member.client(Some(there)).await.unwrap(),
        ]
    }

    /// One VM of the project on each node.
    async fn vms(&self, project: &str) -> [Vm; 2] {
        let client = self.alice.client(None).await.unwrap();
        let on = async |node: &str| {
            let name = format!("{project}-{node}");
            let vm = create(&client, &name, project, Some(node), json!({})).await;
            settled(&client, &vm.unwrap()).await
        };
        [on("home").await, on("attic").await]
    }

    async fn audit(&self, denied: bool) -> Vec<AuditRecord> {
        let client = self.alice.client(None).await.unwrap();
        let query = AuditQuery {
            limit: Some(1000),
            denied,
            ..AuditQuery::default()
        };
        let list = client.call(&ops::AUDIT_LIST, NoPath {}, query, NoBody);
        list.await.unwrap().items
    }
}

/// Every kind of policy object through one function, because the rules are the same for all.
async fn put(client: &Client, kind: &str, name: &str, spec: Value) -> Result<(), ClientError> {
    let path = || NamePath {
        name: name.parse().unwrap(),
    };
    fn request<S: serde::de::DeserializeOwned>(spec: Value) -> S {
        serde_json::from_value(json!({ "spec": spec })).unwrap()
    }
    let query = PutQuery::default();
    match kind {
        "projects" => drop(
            client
                .call(&ops::PROJECT_PUT, path(), query, request(spec))
                .await?,
        ),
        "users" => drop(
            client
                .call(&ops::USER_PUT, path(), query, request(spec))
                .await?,
        ),
        "groups" => drop(
            client
                .call(&ops::GROUP_PUT, path(), query, request(spec))
                .await?,
        ),
        "roles" => drop(
            client
                .call(&ops::ROLE_PUT, path(), query, request(spec))
                .await?,
        ),
        "acl" => drop(
            client
                .call(&ops::ACL_PUT, path(), query, request(spec))
                .await?,
        ),
        "tokens" => drop(
            client
                .call(&ops::TOKEN_PUT, path(), query, request(spec))
                .await?,
        ),
        "grants" => drop(
            client
                .call(&ops::GRANT_PUT, path(), query, request(spec))
                .await?,
        ),
        _ => panic!("no kind {kind}"),
    }
    Ok(())
}

async fn create(
    client: &Client,
    name: &str,
    project: &str,
    node: Option<&str>,
    mut spec: Value,
) -> Result<Vm, ClientError> {
    spec["memory"] = json!({ "mib": 128 });
    spec["protected"] = json!(false);
    if let Some(node) = node {
        spec["placement"] = json!({ "target": { "node": node } });
    }
    let request: CreateVm = serde_json::from_value(json!({
        "id": new_id(),
        "name": name,
        "project": project,
        "spec": spec,
    }))
    .unwrap();
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, request);
    let created = created.await?;
    client.wait(&created.operation, NEWS).await?;
    Ok(created.vm)
}

fn new_id() -> VmId {
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    let now = roost_types::UnixMillis(now.as_millis().try_into().unwrap());
    VmId::new(now, rand::random())
}

fn by_id(vm: &Vm) -> VmPath {
    VmPath {
        vm: VmRef::Id(vm.metadata.id.parse().unwrap()),
    }
}

async fn settled(client: &Client, vm: &Vm) -> Vm {
    let deadline = Instant::now() + NEWS;
    loop {
        let query = Default::default();
        let vm = client.call(&ops::VM_GET, by_id(vm), query, NoBody);
        let vm = vm.await.unwrap();
        if vm.status.lock.is_none() {
            return vm;
        }
        assert!(Instant::now() < deadline, "{vm:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// What the API answered, without what differs between any two answers.
fn refusal<T: std::fmt::Debug>(result: Result<T, ClientError>) -> (u16, Value) {
    let error = match result {
        Ok(done) => panic!("it worked: {done:?}"),
        Err(error) => error,
    };
    let problem = error.problem().unwrap_or_else(|| panic!("{error}"));
    let mut body = serde_json::to_value(problem).unwrap();
    body.as_object_mut().unwrap().remove("requestId");
    (problem.status, body)
}

fn assert_forbidden<T: std::fmt::Debug>(what: &str, result: Result<T, ClientError>) {
    let (status, body) = refusal(result);
    assert_eq!(status, 403, "{what}: {body}");
}

/// Everything that changes one VM or looks into it.
async fn assert_cannot_touch(client: &Client, vm: &Vm) {
    let force = DeleteVmQuery {
        force: true,
        ..DeleteVmQuery::default()
    };
    let power = PowerQuery::default;
    let patch = serde_json::from_value(json!({ "spec": { "cpu": { "vcpus": 2 } } })).unwrap();
    let patch = client.call(&ops::VM_PATCH, by_id(vm), PutQuery::default(), patch);
    let request = PutRequest {
        labels: Default::default(),
        spec: vm.spec.clone(),
    };
    let put = client.call(&ops::VM_PUT, by_id(vm), PutQuery::default(), request);
    let stop = client.call(&ops::VM_STOP, by_id(vm), power(), NoBody);
    let start = client.call(&ops::VM_START, by_id(vm), power(), NoBody);
    let reset = client.call(&ops::VM_RESET, by_id(vm), power(), NoBody);
    let delete = client.call(&ops::VM_DELETE, by_id(vm), force, NoBody);
    assert_forbidden("patch", patch.await);
    assert_forbidden("put", put.await);
    assert_forbidden("stop", stop.await);
    assert_forbidden("start", start.await);
    assert_forbidden("reset", reset.await);
    assert_forbidden("delete", delete.await);
    let console = client.stream(&ops::VM_CONSOLE, by_id(vm), ConsoleQuery::default());
    assert_forbidden("console", console.await.map(drop));
}

async fn names(client: &Client) -> Vec<String> {
    let list = client.call(&ops::VM_LIST, NoPath {}, ListQuery::default(), NoBody);
    let list = list.await.unwrap();
    assert!(list.unreachable.is_empty(), "{:?}", list.unreachable);
    let vms = list.items.into_iter();
    let mut names: Vec<_> = vms.map(|vm| vm.metadata.name.to_string()).collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization vm.list on fake-x86_64; refuses vm.create vm.put vm.patch vm.stop vm.start vm.reset vm.delete vm.console project.put on fake-x86_64"]
async fn a_viewer_sees_everything_and_changes_nothing() {
    let fleet = Fleet::new().await;
    let vms = fleet.vms("lab").await;
    let vera = fleet.member("vera", &[("/", "viewer")]).await;
    for client in fleet.entrances(&vera).await {
        assert_eq!(names(&client).await, ["lab-attic", "lab-home"]);
        for vm in &vms {
            assert_cannot_touch(&client, vm).await;
        }
        let created = create(&client, "own", "lab", None, json!({})).await;
        assert_forbidden("create", created);
        assert_forbidden("role", put(&client, "projects", "own", json!({})).await);
    }
    let alice = fleet.alice.client(None).await.unwrap();
    for vm in &vms {
        let now = settled(&alice, vm).await;
        assert_eq!(
            (&now.spec, now.status.incarnation),
            (&vm.spec, vm.status.incarnation)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization vm.list operation.list vm.start vm.stop on fake-x86_64; refuses vm.get vm.create on fake-x86_64"]
async fn an_operator_of_one_project_learns_nothing_of_another() {
    let fleet = Fleet::new().await;
    let lab = fleet.vms("lab").await;
    let yard = fleet.vms("yard").await;
    let roles = [
        ("/projects/yard", "operator"),
        ("/nodes/home", "operator"),
        ("/nodes/attic", "operator"),
    ];
    let oscar = fleet.member("oscar", &roles).await;
    for (n, client) in fleet.entrances(&oscar).await.iter().enumerate() {
        // A list asks both nodes.
        assert_eq!(names(client).await, ["yard-attic", "yard-home"]);
        for vm in &lab {
            assert_cannot_touch(client, vm).await;
            let get = |path, project: Option<&str>| {
                let query = roost_api::ProjectQuery {
                    project: project.map(|project| project.parse().unwrap()),
                };
                client.call(&ops::VM_GET, path, query, NoBody)
            };
            let (status, exists) = refusal(get(by_id(vm), None).await);
            let guess = new_id();
            let absent = VmPath {
                vm: VmRef::Id(guess),
            };
            let (_, absent) = refusal(get(absent, None).await);
            let same = |body: &Value, of: &str| body.to_string().replace(of, "?");
            assert_eq!(status, 403);
            let guess = guess.to_string();
            assert_eq!(same(&exists, &vm.metadata.id), same(&absent, &guess));

            let named = |name: &str| VmPath {
                vm: VmRef::Name(name.parse().unwrap()),
            };
            let name = vm.metadata.name.as_str();
            let (status, exists) = refusal(get(named(name), Some("lab")).await);
            let (_, absent) = refusal(get(named("nothing"), Some("lab")).await);
            assert_eq!(status, 403);
            assert_eq!(same(&exists, name), same(&absent, "nothing"));
        }
        for node in [None, Some("home"), Some("attic")] {
            let created = create(client, "own", "lab", node, json!({})).await;
            assert_forbidden("a VM in the project of others", created);
        }
        for vm in &yard {
            let stop = client.call(&ops::VM_STOP, by_id(vm), PowerQuery::default(), NoBody);
            client.wait(&stop.await.unwrap(), NEWS).await.unwrap();
            let start = client.call(&ops::VM_START, by_id(vm), PowerQuery::default(), NoBody);
            client.wait(&start.await.unwrap(), NEWS).await.unwrap();
        }
        let own = create(
            client,
            &format!("own-{n}"),
            "yard",
            Some("attic"),
            json!({}),
        )
        .await
        .unwrap();
        let force = DeleteVmQuery {
            force: true,
            ..DeleteVmQuery::default()
        };
        let delete = client.call(&ops::VM_DELETE, by_id(&own), force, NoBody);
        client.wait(&delete.await.unwrap(), NEWS).await.unwrap();
        // An operation tells about its VM.
        let operations = client.call(
            &ops::OPERATION_LIST,
            NoPath {},
            ListQuery::default(),
            NoBody,
        );
        let lab: Vec<_> = lab.iter().map(|vm| vm.metadata.id.clone()).collect();
        let text = serde_json::to_string(&operations.await.unwrap()).unwrap();
        assert!(lab.iter().all(|id| !text.contains(id)), "{text}");
    }
}

/// Whoever is root on one node asks through its socket. The node passes the request on, and says
/// for whom.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization vm.list on fake-x86_64; refuses vm.get vm.create acl.put user.put on fake-x86_64"]
async fn root_of_one_node_is_nobody_on_another() {
    let fleet = Fleet::new().await;
    let [on_home, on_attic] = fleet.vms("lab").await;
    let root = fleet.attic.client().await.unwrap();
    let get = async |vm: &Vm| {
        let query = Default::default();
        root.call(&ops::VM_GET, by_id(vm), query, NoBody).await
    };
    assert_eq!(
        get(&on_attic).await.unwrap().metadata.id,
        on_attic.metadata.id
    );
    assert_forbidden("a VM of another node", get(&on_home).await);
    assert_cannot_touch(&root, &on_home).await;
    assert_eq!(names(&root).await, ["lab-attic"]);
    let created = create(&root, "own", "lab", Some("home"), json!({})).await;
    assert_forbidden("a VM on another node", created);
    let admin = json!({ "path": "/", "subject": { "user": "alice" }, "role": "admin" });
    assert_forbidden("policy", put(&root, "acl", "more", admin).await);
    assert_forbidden("policy", put(&root, "users", "mallory", json!({})).await);
    // Root of the home node owns the policy, so it can.
    let root = fleet.home.client().await.unwrap();
    put(&root, "users", "bob", json!({})).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization node.put on fake-x86_64; refuses vm.get on fake-x86_64"]
async fn rights_on_a_node_are_none_on_the_vms_of_others() {
    let fleet = Fleet::new().await;
    let [_, on_attic] = fleet.vms("lab").await;
    let client = fleet.alice.client(None).await.unwrap();
    let attic = roost_api::NodePath {
        node: "attic".parse().unwrap(),
    };
    let spec = serde_json::from_value(json!({ "spec": { "pools": ["gpu"] } })).unwrap();
    let put = client.call(&ops::NODE_PUT, attic, PutQuery::default(), spec);
    put.await.unwrap();
    for (user, path) in [("pat", "/pools/gpu"), ("nell", "/nodes/attic")] {
        let member = fleet.member(user, &[(path, "operator")]).await;
        for client in fleet.entrances(&member).await {
            assert_eq!(names(&client).await, Vec::<String>::new(), "{path}");
            assert_cannot_touch(&client, &on_attic).await;
            let get = client.call(&ops::VM_GET, by_id(&on_attic), Default::default(), NoBody);
            assert_forbidden(path, get.await);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization role.put acl.put project.get on fake-x86_64; refuses vm.get vm.stop on fake-x86_64"]
async fn a_role_gives_what_it_names_where_it_is_given() {
    let fleet = Fleet::new().await;
    let [vm, _] = fleet.vms("lab").await;
    let role = json!({ "privileges": ["vm.console"] });
    fleet.put("roles", "watcher", role).await.unwrap();
    let wanda = fleet.member("wanda", &[("/projects/lab", "watcher")]).await;
    let client = wanda.client(None).await.unwrap();
    let get = client.call(&ops::VM_GET, by_id(&vm), Default::default(), NoBody);
    assert_forbidden("get", get.await);
    let stop = client.call(&ops::VM_STOP, by_id(&vm), PowerQuery::default(), NoBody);
    assert_forbidden("stop", stop.await);
    let console = client.stream(&ops::VM_CONSOLE, by_id(&vm), ConsoleQuery::default());
    // This backend may have no console, but whoever has the role gets as far as that.
    if let Err(error) = console.await {
        assert_ne!(
            error.problem().map(|problem| problem.status),
            Some(403),
            "{error}"
        );
    }

    // Without propagation the entry is about the project and not about what is in it.
    let nora = fleet.member("nora", &[]).await;
    let entry = |propagate: bool| {
        json!({
            "path": "/projects/lab", "subject": { "user": "nora" }, "role": "viewer",
            "propagate": propagate,
        })
    };
    let client = nora.client(None).await.unwrap();
    let project = async || {
        let path = NamePath {
            name: "lab".parse().unwrap(),
        };
        client
            .call(&ops::PROJECT_GET, path, NoQuery {}, NoBody)
            .await
    };
    let get = async || {
        let query = Default::default();
        client.call(&ops::VM_GET, by_id(&vm), query, NoBody).await
    };
    fleet.put("acl", "nora", entry(false)).await.unwrap();
    fleet.in_step().await;
    project().await.unwrap();
    assert_forbidden("a VM of the project", get().await);
    fleet.put("acl", "nora", entry(true)).await.unwrap();
    let deadline = Instant::now() + NEWS;
    while get().await.is_err() {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(100)).await;
    }
}

/// Waits until the node refuses, because the change reaches the nodes one after another. A node may
/// also cut the connection first, and what it thinks of the caller shows on the next one.
async fn soon_refused(client: &Client, vm: &Vm) -> ClientError {
    let deadline = Instant::now() + NEWS;
    loop {
        let get = client.call(&ops::VM_GET, by_id(vm), Default::default(), NoBody);
        match get.await {
            Ok(_) => assert!(Instant::now() < deadline, "it still works"),
            Err(error) if error.is_transient() => assert!(Instant::now() < deadline, "{error}"),
            Err(error) => return error,
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn soon_allowed(client: &Client, vm: &Vm) {
    let deadline = Instant::now() + NEWS;
    loop {
        let get = client.call(&ops::VM_GET, by_id(vm), Default::default(), NoBody);
        let Err(error) = get.await else { return };
        assert!(Instant::now() < deadline, "{error}");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn soon_has(client: &Client, path: &str, privilege: Privilege) {
    let deadline = Instant::now() + NEWS;
    loop {
        let query = EffectiveQuery {
            path: Some(path.parse().unwrap()),
            ..EffectiveQuery::default()
        };
        let rights = client.call(&ops::ACCESS_EFFECTIVE, NoPath {}, query, NoBody);
        if rights.await.unwrap().privileges.contains(&privilege) {
            return;
        }
        assert!(Instant::now() < deadline, "no {privilege} at {path}");
        sleep(Duration::from_millis(100)).await;
    }
}

/// A connection that was open before is refused by the API, and a new one is not even admitted.
fn assert_shut_out(error: ClientError) {
    if !matches!(error, ClientError::Dial(DialError::NotAdmitted(_))) {
        assert_forbidden("a disabled user", Err::<(), _>(error));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization acl.delete acl.put user.put event.watch on fake-x86_64; refuses vm.get on fake-x86_64"]
async fn a_change_counts_on_every_node_and_for_what_is_open() {
    let fleet = Fleet::new().await;
    let vms = fleet.vms("lab").await;
    let vera = fleet.member("vera", &[("/projects/lab", "operator")]).await;
    let clients = fleet.entrances(&vera).await;
    let mut events = Vec::new();
    for (client, vm) in clients.iter().zip(&vms) {
        let get = client.call(&ops::VM_GET, by_id(vm), Default::default(), NoBody);
        get.await.unwrap();
        let watch = client.watch(&ops::EVENT_WATCH, NoPath {}, EventQuery::default());
        events.push(watch.await.unwrap());
    }
    let alice = fleet.alice.client(None).await.unwrap();
    let path = NamePath {
        name: "vera-0".parse().unwrap(),
    };
    alice
        .call(&ops::ACL_DELETE, path, DeleteQuery::default(), NoBody)
        .await
        .unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        let error = soon_refused(client, vm).await;
        assert_forbidden("without the role", Err::<(), _>(error));
    }
    let again =
        json!({ "path": "/projects/lab", "subject": { "user": "vera" }, "role": "operator" });
    fleet.put("acl", "vera-0", again).await.unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        soon_allowed(client, vm).await;
    }
    // A user who is disabled is nobody in spite of the role, and whatever is open ends.
    let disabled = json!({ "disabled": true });
    fleet.put("users", "vera", disabled).await.unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        assert_shut_out(soon_refused(client, vm).await);
    }
    for mut events in events {
        let ends = async { while let Ok(Some(_)) = events.next().await {} };
        timeout(NEWS, ends).await.expect("the events go on");
    }
}

/// What repeats is counted for a while before it is written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows audit.list access.authorization on fake-x86_64"]
async fn a_restart_forgets_no_refusal() {
    let options = InstanceOptions {
        target: Target::Fake,
        ..InstanceOptions::default()
    };
    let mut node = Instance::start(options).await.unwrap();
    let root = node.client().await.unwrap();
    let asks = 5;
    for _ in 0..asks {
        // Only another node may ask this.
        let request = LocateRequest {
            vm: VmRef::Id(new_id()),
            project: Name::default_project(),
        };
        let locate = root.call(&ops::NODERPC_LOCATE, NoPath {}, NoQuery {}, request);
        assert_forbidden("locate", locate.await);
    }
    node.stop_daemon().await.unwrap();
    node.start_daemon().await.unwrap();
    let query = AuditQuery {
        denied: true,
        ..AuditQuery::default()
    };
    let log = node.client().await.unwrap();
    let log = log.call(&ops::AUDIT_LIST, NoPath {}, query, NoBody).await;
    let log = log.unwrap().items.into_iter();
    let refused = log.filter(|record| record.op == ops::NODERPC_LOCATE.spec.id);
    assert_eq!(refused.map(|record| record.count).sum::<u32>(), asks);
}

/// Needs a VMM, because only its console is open for longer than a request.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization vm.console acl.delete on kvm-x86_64"]
async fn a_console_closes_when_the_right_to_it_ends() {
    let options = InstanceOptions {
        listen: true,
        node_name: Some("home".into()),
        ..InstanceOptions::default()
    };
    let home = Instance::start(options).await.unwrap();
    home.add_user("vera", Some("operator")).await.unwrap();
    let vera = home.add_device("vera", "laptop", None).await.unwrap();
    let root = home.client().await.unwrap();
    // The firmware talks to the serial port, so no guest is needed.
    let vm = create(&root, "web", "default", None, json!({}))
        .await
        .unwrap();
    let client = vera.client(None).await.unwrap();
    let query = ConsoleQuery {
        replay_bytes: Some(1 << 16),
        ..ConsoleQuery::default()
    };
    let console = client.stream(&ops::VM_CONSOLE, by_id(&vm), query);
    let mut console = console.await.unwrap();
    let said = timeout(NEWS, console.recv()).await.unwrap().unwrap();
    assert!(said.is_some());
    let path = NamePath {
        name: "vera".parse().unwrap(),
    };
    let delete = root.call(&ops::ACL_DELETE, path, DeleteQuery::default(), NoBody);
    delete.await.unwrap();
    let ended = async {
        loop {
            match console.recv().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the console ended as if the VM had stopped"),
                Err(error) => return error,
            }
        }
    };
    let ended = timeout(NEWS, ended).await.expect("the console stays open");
    assert!(matches!(&ended, StreamError::Ended(_)), "{ended}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization token.put vm.list on fake-x86_64; refuses vm.get vm.delete on fake-x86_64"]
async fn a_token_does_less_than_its_owner_and_nothing_without() {
    let fleet = Fleet::new().await;
    let vms = fleet.vms("lab").await;
    fleet.home.add_user("bob", Some("operator")).await.unwrap();
    let token = |key| TokenSpec {
        owner: "bob".parse().unwrap(),
        public_key: key,
        // Less than bob has, so all that he may do more is refused.
        roles: vec![TokenRole {
            path: "/projects/lab".parse().unwrap(),
            role: "viewer".parse().unwrap(),
            propagate: true,
        }],
        expires_at: None,
    };
    let token = fleet.home.add_token("ci", token).await.unwrap();
    let clients = fleet.entrances(&token).await;
    for client in &clients {
        assert_eq!(names(client).await, ["lab-attic", "lab-home"]);
        for vm in &vms {
            assert_cannot_touch(client, vm).await;
        }
    }
    let less = json!({ "path": "/projects/yard", "subject": { "user": "bob" }, "role": "viewer" });
    fleet.put("acl", "bob", less).await.unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        let error = soon_refused(client, vm).await;
        assert_forbidden("more than the owner", Err::<(), _>(error));
    }
    let more = json!({ "path": "/", "subject": { "user": "bob" }, "role": "operator" });
    fleet.put("acl", "bob", more).await.unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        soon_allowed(client, vm).await;
    }
    let disabled = json!({ "disabled": true });
    fleet.put("users", "bob", disabled).await.unwrap();
    for (client, vm) in clients.iter().zip(&vms) {
        assert_shut_out(soon_refused(client, vm).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization access.effective acl.put on fake-x86_64; refuses acl.put acl.delete group.put role.put user.put token.put grant.put on fake-x86_64"]
async fn nobody_gives_what_they_do_not_have() {
    let fleet = Fleet::new().await;
    let role = json!({ "privileges": ["access.read", "access.modify", "key.manage", "grant.modify", "vm.read"] });
    fleet.put("roles", "clerk", role).await.unwrap();
    fleet
        .put("groups", "staff", json!({ "members": [] }))
        .await
        .unwrap();
    let staff = json!({ "path": "/", "subject": { "group": "staff" }, "role": "admin" });
    fleet.put("acl", "staff", staff).await.unwrap();
    let carol = fleet.member("carol", &[("/", "clerk")]).await;
    let key = |n: u8| roost_auth::SoftwareKey::from_secret(&[n; 32]).unwrap();
    let key = |n| roost_auth::Signer::public(&key(n));
    let me = json!({ "user": "carol" });
    for client in fleet.entrances(&carol).await {
        for (kind, name, spec) in [
            (
                "acl",
                "more",
                json!({ "path": "/", "subject": me, "role": "admin" }),
            ),
            (
                "acl",
                "more",
                json!({ "path": "/projects/lab", "subject": me, "role": "operator" }),
            ),
            ("groups", "staff", json!({ "members": ["carol"] })),
            (
                "roles",
                "clerk",
                json!({ "privileges": ["access.modify", "vm.delete"] }),
            ),
            (
                "users",
                "alice",
                json!({ "localUids": { "home": 4_000_000 } }),
            ),
            (
                "tokens",
                "more",
                json!({
                    "owner": "alice", "publicKey": key(1),
                    "roles": [{ "path": "/", "role": "admin" }],
                }),
            ),
            (
                "grants",
                "more",
                json!({
                    "project": "lab", "privileges": ["vm.power"], "ceilings": { "maxVms": 3 },
                }),
            ),
        ] {
            let result = put(&client, kind, name, spec.clone()).await;
            assert_forbidden(&format!("{kind} {spec}"), result);
        }
        // What carol has may be given on.
        let same = json!({ "path": "/", "subject": { "user": "alice" }, "role": "clerk" });
        put(&client, "acl", "same", same).await.unwrap();
    }
    // The last administrator stays one, even when root asks.
    let root = fleet.home.client().await.unwrap();
    let delete = async |name: &str| {
        let path = NamePath {
            name: name.parse::<Name>().unwrap(),
        };
        let query = DeleteQuery::default();
        root.call(&ops::ACL_DELETE, path, query, NoBody).await
    };
    delete("alice").await.unwrap();
    let (status, body) = refusal(delete("owner-admin").await);
    assert_eq!(status, 403, "{body}");
    assert!(body.to_string().contains("administer"), "{body}");
    // Alice has what the other entry gives, and the clerk's role was among those.
    for alice in fleet.entrances(&fleet.alice).await {
        let query = EffectiveQuery::default();
        let rights = alice.call(&ops::ACCESS_EFFECTIVE, NoPath {}, query, NoBody);
        let rights = rights.await.unwrap().privileges;
        assert!(rights.contains(&Privilege::AccessModify), "{rights:?}");
        assert!(!rights.contains(&Privilege::VmDelete), "{rights:?}");
    }
}

/// A VM uses more than its project, and its creator needs rights on all of it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization access.effective on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn what_a_vm_uses_needs_rights_too() {
    let fleet = Fleet::new().await;
    let oscar = fleet
        .member("oscar", &[("/projects/yard", "operator")])
        .await;
    let forward = |address: &str| {
        json!({ "nics": { "lan": { "forwards": {
            "web": { "guestPort": 80, "hostAddress": address },
        } } } })
    };
    let volume = json!({ "disks": { "data": { "source": { "volume": "secrets" } } } });
    let image = json!({ "disks": { "root": { "source": { "image": "gold" }, "size": 8 } } });
    // An operator may use every volume of the project, so this takes somebody who can do less.
    let role = json!({
        "privileges": [
            "vm.create", "vm.persist", "vm.read", "node.target", "network.use", "storage.use",
        ],
    });
    fleet.put("roles", "maker", role).await.unwrap();
    let wide = [
        ("/projects/yard", "maker"),
        ("/nodes/home", "maker"),
        ("/nodes/attic", "maker"),
    ];
    let mara = fleet.member("mara", &wide).await;
    for client in fleet.entrances(&oscar).await {
        // Whoever leaves the choice to the fleet needs no right on a node. The project gives none.
        for node in ["home", "attic"] {
            let created = create(&client, "own", "yard", Some(node), json!({})).await;
            assert_forbidden("a node", created);
        }
    }
    for (n, node) in ["home", "attic"].iter().enumerate() {
        let entry = json!({
            "path": format!("/nodes/{node}"), "subject": { "user": "oscar" }, "role": "operator",
        });
        fleet
            .put("acl", &format!("oscar-node-{n}"), entry)
            .await
            .unwrap();
    }
    for client in fleet.entrances(&oscar).await {
        for node in ["/nodes/home", "/nodes/attic"] {
            soon_has(&client, node, Privilege::NodeTarget).await;
        }
    }
    for (n, client) in fleet.entrances(&oscar).await.iter().enumerate() {
        for node in ["home", "attic"] {
            for (what, spec) in [
                ("every interface", forward("0.0.0.0")),
                ("an image", image.clone()),
            ] {
                let created = create(client, "own", "yard", Some(node), spec).await;
                assert_forbidden(what, created);
            }
            let name = format!("own-{n}-{node}");
            let made = create(client, &name, "yard", Some(node), forward("127.0.0.1")).await;
            made.unwrap();
        }
    }
    for client in fleet.entrances(&mara).await {
        for node in ["home", "attic"] {
            let created = create(&client, "own", "yard", Some(node), volume.clone()).await;
            assert_forbidden("a volume", created);
        }
    }
}

/// The entries are those that the README tells people to make.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization vm.create on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn somebody_with_one_project_needs_an_image_and_a_pool() {
    let fleet = Fleet::new().await;
    let upload = Upload::new(std::io::Cursor::new(vec![0; 1 << 20]));
    let upload = upload.await.unwrap();
    let query = ImportQuery {
        sha256: Some(upload.sha256()),
        format: Some(ImageFormat::Raw),
        ..ImportQuery::default()
    };
    let path = ImagePath {
        image: "tiny".parse().unwrap(),
    };
    let home = fleet.alice.client(Some(fleet.nodes[0])).await.unwrap();
    let image = home.upload(&ops::IMAGE_IMPORT, path, query, upload);
    image.await.unwrap();

    let disk = json!({ "disks": { "root": { "source": { "image": "tiny" } } } });
    let project = ("/projects/lab", "operator");
    let (images, pool) = (("/images", "tenant"), ("/storage/default", "tenant"));
    for (user, roles) in [
        ("bob", &[project, pool][..]),
        ("carol", &[project, images]),
        ("dora", &[project, images, pool]),
        ("ana", &[project, ("/", "tenant")]),
    ] {
        let member = fleet.member(user, roles).await;
        for (n, client) in fleet.entrances(&member).await.iter().enumerate() {
            let name = format!("{user}-{n}");
            let created = create(client, &name, "lab", None, disk.clone()).await;
            if matches!(user, "ana" | "dora") {
                created.unwrap();
            } else {
                assert_forbidden(user, created);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows audit.list access.authorization on fake-x86_64; refuses vm.delete on fake-x86_64"]
async fn the_log_says_who_was_allowed_and_who_was_not() {
    let fleet = Fleet::new().await;
    let vms = fleet.vms("lab").await;
    let vera = fleet.member("vera", &[("/", "viewer")]).await;
    for client in fleet.entrances(&vera).await {
        for vm in &vms {
            assert_cannot_touch(&client, vm).await;
        }
    }
    let is = |record: &AuditRecord, name: &str| {
        let user = record.principal.as_ref();
        user.is_some_and(|who| matches!(who, Principal::User { user, .. } if user.as_str() == name))
    };
    let log = fleet.audit(false).await;
    for node in fleet.nodes {
        let of = |op: &str| {
            let records = log
                .iter()
                .filter(|record| record.op == op && record.node == node);
            records.collect::<Vec<_>>()
        };
        // The node that was asked refuses, also when the VM is on another one.
        let denied = of("vm.delete");
        for vm in &vms {
            let about = |record: &&&AuditRecord| record.target.contains(&vm.metadata.id);
            let denied = denied.iter().find(about).unwrap();
            assert!(is(denied, "vera"), "{denied:?}");
            assert!(matches!(denied.verdict, Verdict::Deny { .. }), "{denied:?}");
            assert!(denied.proof.is_some());
        }
        let created = of("vm.create");
        let created = created.iter().find(|record| is(record, "alice"));
        assert!(matches!(created.unwrap().verdict, Verdict::Allow { .. }));
    }
    let denials = fleet.audit(true).await;
    assert!(!denials.is_empty());
    let allowed = |record: &&AuditRecord| matches!(record.verdict, Verdict::Allow { .. });
    assert_eq!(denials.iter().find(allowed), None);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows audit.list access.authorization on fake-x86_64; refuses vm.get on fake-x86_64"]
async fn a_flood_of_denials_neither_fills_the_log_nor_stops_anybody() {
    let fleet = Fleet::new().await;
    let [vm, _] = fleet.vms("lab").await;
    let mallory = fleet.member("mallory", &[]).await;
    let before = fleet.audit(true).await.len();
    let flood = async {
        let client = mallory.client(Some(fleet.nodes[0])).await.unwrap();
        let mut refused = 0u32;
        for _ in 0..1500 {
            let get = client.call(&ops::VM_GET, by_id(&vm), Default::default(), NoBody);
            let (status, body) = refusal(get.await);
            assert!([403, 429].contains(&status), "{body}");
            refused += 1;
        }
        refused
    };
    let work = async {
        let mut slowest = Duration::ZERO;
        for n in 0..20 {
            let since = Instant::now();
            let name = format!("p{n}");
            fleet.put("projects", &name, json!({})).await.unwrap();
            slowest = slowest.max(since.elapsed());
        }
        slowest
    };
    let (refused, slowest) = tokio::join!(flood, work);
    assert_eq!(refused, 1500);
    assert!(slowest < Duration::from_secs(10), "{slowest:?}");
    let after = fleet.audit(true).await;
    assert!(after.len() - before < 200, "{} records", after.len());
    let counted: u64 = (after.iter())
        .filter(|record| record.op == "vm.get")
        .map(|record| u64::from(record.count))
        .sum();
    assert!(counted > 100, "{counted}");
}

/// Not only the CLI speaks to the API, so nothing may depend on what the CLI checks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization operation.list on fake-x86_64; refuses operation.get on fake-x86_64"]
async fn a_guessed_operation_says_nothing() {
    let fleet = Fleet::new().await;
    let vms = fleet.vms("lab").await;
    let oscar = fleet
        .member("oscar", &[("/projects/yard", "operator")])
        .await;
    let alice = fleet.alice.client(None).await.unwrap();
    let list = alice.call(
        &ops::OPERATION_LIST,
        NoPath {},
        ListQuery::default(),
        NoBody,
    );
    let known = list.await.unwrap().items;
    assert!(known.len() >= vms.len());
    for client in fleet.entrances(&oscar).await {
        for operation in &known {
            let get = async |id: OperationId| {
                let path = roost_api::OperationPath { operation: id };
                let query = roost_api::OperationQuery {
                    node: Some(roost_auth::NodeRef::Id(operation.node)),
                };
                refusal(client.call(&ops::OPERATION_GET, path, query, NoBody).await)
            };
            let guess: OperationId = "01900000-0000-7000-8000-00000000abcd".parse().unwrap();
            let (status, exists) = get(operation.id).await;
            let (_, absent) = get(guess).await;
            assert_eq!(status, 403, "{exists}");
            let exists = exists.to_string().replace(&operation.id.to_string(), "?");
            assert_eq!(exists, absent.to_string().replace(&guess.to_string(), "?"));
        }
    }
}
