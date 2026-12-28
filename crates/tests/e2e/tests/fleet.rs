//! Three daemons that become one fleet, and what is left of it when one of them is dead or hostile.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeSet,
    fs,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use roost_api::{
    AppendChange, AuditQuery, AuditRecord, CapacityOverride, ConsoleQuery, CreateInvite, CreateVm,
    DeleteVmQuery, ImagePath, ImportQuery, JoinFleet, List, ListQuery, NamePath, NoBody, NoPath,
    NoQuery, Node, NodePath, NodeSettings, NodeSpec, OpState, Operation, PowerQuery, Problem,
    ProblemCode, ProjectQuery, PutQuery, PutRequest, RosterHead, RosterPage, RosterSync,
    StreamChannel, Vm, VmCreated, VmPath, ops,
};
use roost_auth::{
    BodyDigest, ChannelPrincipal, Creator, KeyDirectory as _, NodeRef, OwnerChain, PolicyKind,
    RequestProof, RequestTarget, Signed, Signer as _, SignerId, SoftwareKey, UserSpec, WorkloadId,
    headers_digest,
};
use roost_client::{
    Client, ClientError, ConnectOptions, Context, KeyKind, KeyRef, Upload, save_key,
};
use roost_e2e::{Instance, InstanceOptions, Target, fixture};
use roost_fleet_core::{
    InviteGrant, InviteKind, InviteToken, NodeAddr, Origin, Removed, Roster, RosterOp, SecretBytes,
    Tombstone,
};
use roost_spec::{PlacementTarget, VmPhase, VmSpec};
use roost_transport::{ApiStream, DialError, NoHello};
use roost_transport_iroh::{IrohConfig, IrohTransport, PathPolicy, endpoint_key};
use roost_types::{
    Blake3, DeviceId, FleetId, ImageFormat, Incarnation, InviteId, Labels, MiB, Millis, Name,
    NodeId, UnixMillis, VmId, VmRef,
};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, sleep, timeout},
};

const AUTHORITY: u8 = 200;
const LAPTOP: u8 = 201;
const PHONE: u8 = 202;
const HOUR: Millis = Millis(3_600_000);
const PATIENCE: Duration = Duration::from_secs(60);
/// For a real guest that boots on a busy machine.
const BOOT: Duration = Duration::from_secs(400);

fn name(text: &str) -> Name {
    text.parse().unwrap()
}

fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

fn now() -> UnixMillis {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    UnixMillis(since.as_millis() as u64)
}

fn unique() -> [u8; 16] {
    rand::random()
}

fn device(n: u8) -> SignerId {
    SignerId::Device(DeviceId::from_digest(&key(n).public().digest()))
}

async fn eventually<T>(what: &str, mut ask: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(answer) = ask().await {
            return answer;
        }
        assert!(Instant::now() < deadline, "waited too long until {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

fn code<T: std::fmt::Debug>(result: Result<T, ClientError>) -> ProblemCode {
    let error = result.unwrap_err();
    match error.problem() {
        Some(problem) => problem.code,
        None => panic!("{error}"),
    }
}

/// Alice owns the fleet. The first node is its home.
struct Lab {
    nodes: Vec<Instance>,
    ids: Vec<NodeId>,
    keys: TempDir,
}

fn called(at: usize) -> String {
    format!("roost-{}", at + 1)
}

async fn start(at: usize, config: &str) -> Instance {
    let options = InstanceOptions {
        target: Target::Fake,
        listen: true,
        node_name: Some(called(at)),
        ..InstanceOptions::default()
    };
    Instance::start_with(options, config).await.unwrap()
}

/// What a node says about itself, over its own socket.
async fn roster(node: &Instance) -> Arc<Roster> {
    node.client().await.unwrap().roster().await.unwrap()
}

/// The user who has the name now.
fn creator(roster: &Roster, user: &str) -> Creator {
    let found = roster.policy().unique(PolicyKind::User, &name(user));
    Creator::User(found.unwrap())
}

fn address(roster: &Roster, node: NodeId) -> NodeAddr {
    let record = roster.node(&node).unwrap();
    NodeAddr {
        node,
        transport_key: record.transport_key,
        direct: record.addrs.clone(),
        relays: Vec::new(),
    }
}

impl Lab {
    /// Nodes that nobody has connected yet. The first one belongs to Alice, by its configuration.
    async fn apart(count: usize) -> Self {
        let config = format!(
            "[fleet.admins.alice]\nauthority = \"{}\"\ndevices = {{ laptop = \"{}\", phone = \"{}\" }}\n",
            key(AUTHORITY).public(),
            key(LAPTOP).public(),
            key(PHONE).public(),
        );
        let mut nodes = vec![start(0, &config).await];
        for at in 1..count {
            nodes.push(start(at, "").await);
        }
        let mut ids = Vec::new();
        for node in &nodes {
            let client = node.client().await.unwrap();
            let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
            ids.push(fleet.await.unwrap().node);
        }
        let keys = TempDir::with_prefix("roost-test-").unwrap();
        for n in [LAPTOP, PHONE] {
            save_key(&keys.path().join(n.to_string()), &key(n)).unwrap();
        }
        Self { nodes, ids, keys }
    }

    async fn new(count: usize) -> Self {
        let lab = Self::apart(count).await;
        for at in 1..count {
            lab.join(at).await;
        }
        lab.agree(0..count).await;
        lab
    }

    /// Waits until these nodes have the same roster.
    async fn agree(&self, of: std::ops::Range<usize>) {
        eventually("all nodes have the same roster", async || {
            let first = roster(&self.nodes[of.start]).await;
            for node in &self.nodes[of.clone()] {
                if *roster(node).await != *first {
                    return None;
                }
            }
            Some(())
        })
        .await;
    }

    /// One of Alice's devices, which talks to one node over the network.
    async fn on(&self, at: usize, device: u8) -> Client {
        let roster = roster(&self.nodes[at]).await;
        let mut context = Context {
            name: name("lab"),
            fleet: roster.fleet_id(),
            signer: KeyRef {
                kind: KeyKind::Device,
                file: self.keys.path().join(device.to_string()),
            },
            user: name("alice"),
            nodes: Vec::new(),
            relays: Vec::new(),
            authorities: Vec::new(),
            home: None,
            members: Vec::new(),
        };
        context.update(&roster).unwrap();
        let options = ConnectOptions {
            node: Some(self.ids[at]),
            timeout: Some(PATIENCE),
            ..ConnectOptions::default()
        };
        Client::fleet(&context, options).await.unwrap()
    }

    async fn alice(&self, at: usize) -> Client {
        self.on(at, LAPTOP).await
    }

    async fn invite(&self, lifetime: Millis) -> (InviteId, String) {
        let secret = [unique(), unique()].concat();
        let once = SoftwareKey::from_secret(&secret).unwrap();
        let roster = roster(&self.nodes[0]).await;
        let grant = InviteGrant {
            fleet: roster.fleet_id(),
            id: InviteGrant::id_of(&once.public()),
            kind: InviteKind::Node {
                labels: Labels::default(),
                pools: BTreeSet::new(),
                explicit_only: false,
            },
            key: once.public(),
            not_after: now().after(lifetime),
        };
        let grant = Signed::sign(&grant, &key(AUTHORITY)).unwrap();
        let token = InviteToken {
            grant: grant.clone(),
            secret: SecretBytes::new(secret),
            home: address(&roster, self.ids[0]),
            relays: Vec::new(),
        };
        let create = CreateInvite { invite: grant };
        let alice = self.alice(0).await;
        let invite = alice.call(&ops::INVITE_CREATE, NoPath {}, NoQuery {}, create);
        (invite.await.unwrap().id, token.to_text().to_string())
    }

    async fn join_with(&self, at: usize, invite: String) -> Result<FleetId, ClientError> {
        let client = self.nodes[at].client().await.unwrap();
        let join = JoinFleet { invite, name: None };
        let fleet = client.call(&ops::FLEET_JOIN, NoPath {}, NoQuery {}, join);
        Ok(fleet.await?.id)
    }

    async fn join(&self, at: usize) {
        let (_, token) = self.invite(HOUR).await;
        self.join_with(at, token).await.unwrap();
    }

    /// Lets a node offer only this much memory, in MiB.
    async fn offer(&self, at: usize, memory: u64) {
        let client = self.nodes[at].client().await.unwrap();
        let settings = NodeSettings {
            capacity: CapacityOverride {
                vcpus: Some(4),
                memory: Some(MiB(memory)),
                ..CapacityOverride::default()
            },
            ..NodeSettings::default()
        };
        let put = PutRequest {
            labels: Labels::default(),
            spec: settings,
        };
        let path = NodePath {
            node: NodeRef::Id(self.ids[at]),
        };
        let done = client.call(
            &ops::NODE_SETTINGS_PUT,
            path.clone(),
            PutQuery::default(),
            put,
        );
        done.await.unwrap();
        eventually("the node offers that much", async || {
            let query = ProjectQuery::default();
            let node = client.call(&ops::NODE_GET, path.clone(), query, NoBody);
            (node.await.unwrap().status.capacity.memory == MiB(memory)).then_some(())
        })
        .await;
    }

    async fn shape(&self, at: usize, role: &str, pool: Option<&str>, explicit_only: bool) {
        let put = PutRequest {
            labels: serde_json::from_value(json!({ "role": role })).unwrap(),
            spec: NodeSpec {
                pools: pool.map(name).into_iter().collect(),
                explicit_only,
            },
        };
        let path = NodePath {
            node: NodeRef::Name(name(&called(at))),
        };
        let alice = self.alice(0).await;
        let done = alice.call(&ops::NODE_PUT, path, PutQuery::default(), put);
        done.await.unwrap();
    }

    /// What the node has refused to do.
    async fn refusals(&self, at: usize) -> Vec<AuditRecord> {
        let client = self.nodes[at].client().await.unwrap();
        let query = AuditQuery {
            denied: true,
            local: true,
            ..AuditQuery::default()
        };
        let list = client.call(&ops::AUDIT_LIST, NoPath {}, query, NoBody);
        list.await.unwrap().items
    }
}

fn vm(called: &str, memory: u64) -> CreateVm {
    let mut create: CreateVm = serde_json::from_value(json!({
        "name": called,
        "spec": { "cpu": { "vcpus": 1 }, "memory": { "mib": memory }, "protected": false },
    }))
    .unwrap();
    let id = unique();
    create.id = Some(VmId::new(now(), id[..10].try_into().unwrap()));
    create
}

/// Returns once the VM runs, because nothing else can be done to it before.
async fn create(client: &Client, create: CreateVm) -> Result<VmCreated, ClientError> {
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, create);
    let created = created.await?;
    finish(client, Ok(created.operation.clone())).await;
    Ok(created)
}

fn path(vm: &str) -> VmPath {
    VmPath {
        vm: VmRef::Name(name(vm)),
    }
}

async fn show(client: &Client, vm: &str) -> Result<Vm, ClientError> {
    let query = ProjectQuery::default();
    client.call(&ops::VM_GET, path(vm), query, NoBody).await
}

async fn finish(client: &Client, operation: Result<Operation, ClientError>) {
    let done = client.wait(&operation.unwrap(), PATIENCE).await.unwrap();
    assert_eq!(done.state, OpState::Succeeded, "{:?}", done.error);
}

async fn stop(client: &Client, vm: &str) {
    let query = PowerQuery {
        force: true,
        ..PowerQuery::default()
    };
    let stopped = client.call(&ops::VM_STOP, path(vm), query, NoBody).await;
    finish(client, stopped).await;
}

async fn delete(client: &Client, vm: &str) {
    let query = DeleteVmQuery {
        force: true,
        ..DeleteVmQuery::default()
    };
    let deleted = client.call(&ops::VM_DELETE, path(vm), query, NoBody).await;
    finish(client, deleted).await;
}

async fn list(client: &Client) -> List<Vm> {
    let query = ListQuery::default();
    let list = client.call(&ops::VM_LIST, NoPath {}, query, NoBody);
    list.await.unwrap()
}

async fn put_user(client: &Client, user: &str) -> Result<(), ClientError> {
    let put = PutRequest {
        labels: Labels::default(),
        spec: UserSpec::default(),
    };
    let path = NamePath { name: name(user) };
    let done = client.call(&ops::USER_PUT, path, PutQuery::default(), put);
    done.await.map(drop)
}

/// Whether a node turned the caller away. A request that reached nobody proves nothing.
fn is_turned_away(error: &ClientError) -> bool {
    match error {
        ClientError::Dial(DialError::NotAdmitted(_)) => true,
        ClientError::Api(problem) => matches!(problem.status, 401 | 403),
        _ => false,
    }
}

fn node_of(created: &VmCreated) -> NodeId {
    created.vm.status.node.id
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows vm.create vm.list vm.get vm.stop vm.delete node.list node.get on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn a_vm_goes_where_it_fits_and_answers_from_every_node() {
    let lab = Lab::new(3).await;
    for (at, memory) in [(0, 1024), (1, 2048), (2, 8192)] {
        lab.offer(at, memory).await;
    }
    let alice = lab.alice(0).await;
    let nodes = alice.call(&ops::NODE_LIST, NoPath {}, ListQuery::default(), NoBody);
    let nodes: Vec<Node> = nodes.await.unwrap().items;
    let online = nodes.iter().filter(|node| node.status.online);
    let names: BTreeSet<_> = online.map(|node| node.metadata.name.to_string()).collect();
    assert_eq!(names, (0..3).map(called).collect());
    for node in &nodes {
        let answers = node.status.id == lab.ids[0];
        let path = if answers { "local" } else { "direct" };
        assert_eq!(node.status.path.as_deref(), Some(path));
    }
    // Nobody has placed anything yet, so this node has heard nothing of the other but its name.
    let node = NodeRef::Id(lab.ids[2]);
    let client = lab.alice(1).await;
    let far = client.call(
        &ops::NODE_GET,
        NodePath { node },
        ProjectQuery::default(),
        NoBody,
    );
    let far = far.await.unwrap().status;
    assert!(
        far.online && far.path.as_deref() == Some("direct"),
        "{far:?}"
    );
    assert!(!far.cpu.unwrap().name.is_empty());
    assert_eq!(far.offers.len(), 1, "{:?}", far.offers);

    let created = create(&alice, vm("big", 1536)).await.unwrap();
    assert_eq!(
        node_of(&created),
        lab.ids[2],
        "the most memory is free there"
    );

    lab.shape(1, "build", Some("lab"), false).await;
    lab.shape(2, "build", None, true).await;
    lab.agree(0..3).await;
    let placed = async |entry: usize, called: &str, change: fn(&mut VmSpec)| {
        let mut request = vm(called, 512);
        change(&mut request.spec);
        let created = create(&lab.alice(entry).await, request).await;
        created.map(|created| node_of(&created))
    };
    let on = placed(0, "anywhere", |_| {}).await.unwrap();
    assert_ne!(on, lab.ids[2], "chosen only by name");
    let on = placed(2, "labels", |spec| {
        let labels = json!({ "role": "build" });
        spec.placement.require.node_labels = serde_json::from_value(labels).unwrap();
    });
    assert_eq!(on.await.unwrap(), lab.ids[1]);
    let on = placed(0, "pool", |spec| {
        spec.placement.target = PlacementTarget::Pool(name("lab"));
    });
    assert_eq!(on.await.unwrap(), lab.ids[1]);
    let on = placed(0, "named", |spec| {
        spec.placement.target = PlacementTarget::Node(name("roost-3"));
    });
    assert_eq!(on.await.unwrap(), lab.ids[2]);
    let nowhere = placed(0, "nowhere", |spec| {
        spec.placement.target = PlacementTarget::Pool(name("other"));
    });
    assert_eq!(code(nowhere.await), ProblemCode::NoCapacity);

    // Nobody has to know where a VM is.
    for (at, node) in lab.nodes.iter().enumerate() {
        let alice = lab.alice(at).await;
        assert_eq!(
            show(&alice, "big").await.unwrap().status.node.id,
            lab.ids[2]
        );
        assert_eq!(list(&alice).await.items.len(), 5);
        // Whoever runs the home node runs the fleet, and any other node only itself.
        let root = node.client().await.unwrap();
        let named = root.call(&ops::VM_GET, path("named"), ProjectQuery::default(), NoBody);
        match (at, named.await) {
            (0 | 2, named) => assert_eq!(named.unwrap().status.node.id, lab.ids[2]),
            (_, refused) => {
                let refused = code(refused);
                let hidden = [ProblemCode::Forbidden, ProblemCode::NotFound];
                assert!(hidden.contains(&refused), "{refused:?}");
            }
        }
    }
    let elsewhere = lab.alice(1).await;
    stop(&elsewhere, "big").await;
    assert_eq!(
        show(&alice, "big").await.unwrap().status.phase,
        VmPhase::Stopped
    );
    delete(&elsewhere, "big").await;
    assert_eq!(code(show(&alice, "big").await), ProblemCode::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows vm.create vm.list on fake-x86_64"]
async fn a_node_that_dies_with_a_reservation_is_replaced() {
    let mut lab = Lab::new(3).await;
    for (at, memory) in [(0, 512), (1, 2048), (2, 8192)] {
        lab.offer(at, memory).await;
    }
    lab.nodes[2].kill_daemon().await.unwrap();
    lab.nodes[2].set_failpoints("noderpc.after_reserve=abort");
    let request = vm("web", 1024);
    let alice = lab.alice(0).await;
    // The others have not noticed yet that it was killed, and ask the process that is gone.
    let (created, started) =
        tokio::join!(create(&alice, request.clone()), lab.nodes[2].start_daemon());
    started.unwrap();
    let created = created.unwrap();
    assert_eq!(node_of(&created), lab.ids[1]);

    // The dead node comes back without a second VM.
    let _ = lab.nodes[2].kill_daemon().await;
    lab.nodes[2].set_failpoints("");
    lab.nodes[2].start_daemon().await.unwrap();
    let again = create(&lab.alice(0).await, request).await.unwrap();
    assert_eq!(again.vm.metadata.id, created.vm.metadata.id);
    let all = list(&lab.alice(2).await).await;
    assert_eq!((all.items.len(), all.unreachable.len()), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows vm.create on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn two_nodes_race_for_the_last_slot() {
    let lab = Lab::new(3).await;
    for (at, memory) in [(0, 512), (1, 512), (2, 2048)] {
        lab.offer(at, memory).await;
    }
    let (one, other) = (lab.alice(0).await, lab.alice(1).await);
    let both = tokio::join!(
        create(&one, vm("one", 1536)),
        create(&other, vm("other", 1536))
    );
    let won = [&both.0, &both.1].into_iter().flatten().count();
    assert_eq!(won, 1, "{both:?}");
    let lost = [both.0, both.1].into_iter().find(Result::is_err).unwrap();
    assert_eq!(code(lost), ProblemCode::NoCapacity);
    assert_eq!(list(&one).await.items.len(), 1);
}

/// Every node counts alone, so what is too much for one goes to the next.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.settings.put vm.create on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn a_project_leaves_room_on_every_node() {
    let lab = Lab::new(2).await;
    let alice = lab.alice(0).await;
    let limits = json!({ "limits": { "perNode": { "vms": 1 } } });
    let put = PutRequest {
        labels: Labels::default(),
        spec: serde_json::from_value(limits).unwrap(),
    };
    let done = alice.call(
        &ops::FLEET_SETTINGS_PUT,
        NoPath {},
        PutQuery::default(),
        put,
    );
    done.await.unwrap();
    lab.agree(0..2).await;

    let first = create(&alice, vm("one", 256)).await.unwrap();
    let second = create(&alice, vm("two", 256)).await.unwrap();
    assert_ne!(node_of(&first), node_of(&second));
    let none = create(&alice, vm("three", 256)).await.unwrap_err();
    let problem = none.problem().unwrap();
    assert_eq!(problem.code, ProblemCode::NoCapacity);
    let told = problem
        .detail
        .matches("at most 1 VMs of the project default");
    assert_eq!(told.count(), 2, "{problem}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows fleet.join vm.get on fake-x86_64>fake-x86_64"]
async fn a_node_brings_its_vms_along() {
    // Its owner claims this fleet over the API.
    let (home, other) = (start(0, "").await, start(1, "").await);
    let local = other.client().await.unwrap();
    create(&local, vm("old", 512)).await.unwrap();
    let before = show(&local, "old").await.unwrap();
    let node = home.add_node(&other).await.unwrap();
    let after = show(&home.client().await.unwrap(), "old").await.unwrap();
    assert_eq!(after.metadata.id, before.metadata.id);
    assert_eq!(after.status.node.id, node);
    // Nothing touched the guest.
    assert_eq!(after.status.incarnation, before.status.incarnation);
    assert_eq!(after.status.phase, VmPhase::Running);
}

/// Reads until the console has said this, and forgets everything up to it.
async fn wait_for(console: &mut ApiStream, said: &mut String, text: &str) {
    let deadline = Instant::now() + BOOT;
    while !said.contains(text) {
        let next = timeout(deadline - Instant::now(), console.recv()).await;
        let Ok(Ok(Some((_, data)))) = next else {
            panic!("no {text:?} on the console, only\n{said}");
        };
        said.push_str(&String::from_utf8_lossy(&data));
    }
    let (_, rest) = said.split_once(text).unwrap();
    *said = rest.to_owned();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows image.import vm.create vm.console console.serial on kvm-x86_64>kvm-x86_64"]
async fn a_real_guest_is_used_through_another_node() {
    let mut nodes = Vec::new();
    for at in 0..2 {
        let options = InstanceOptions {
            listen: true,
            node_name: Some(called(at)),
            ..InstanceOptions::default()
        };
        nodes.push(Instance::start(options).await.unwrap());
    }
    let there = nodes[0].add_node(&nodes[1]).await.unwrap();
    let client = nodes[0].client().await.unwrap();

    // Only this node has the image, so the one that runs the VM has to fetch it from here.
    let image = tokio::fs::File::open(fixture("debian-cloud-image")).await;
    let upload = Upload::new(image.unwrap()).await.unwrap();
    let to = ImagePath {
        image: name("debian"),
    };
    let query = ImportQuery {
        sha256: Some(upload.sha256()),
        format: Some(ImageFormat::Qcow2),
        ..ImportQuery::default()
    };
    let imported = client.upload(&ops::IMAGE_IMPORT, to, query, upload).await;
    imported.unwrap();

    let mut web = vm("web", 1024);
    web.spec = serde_json::from_value(json!({
        "cpu": { "vcpus": 2 },
        "memory": { "mib": 1024 },
        "disks": { "root": { "source": { "image": "debian" } } },
        "protected": false,
    }))
    .unwrap();
    web.spec.placement.target = PlacementTarget::Node(name("roost-2"));
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, web);
    let created = created.await.unwrap();
    assert_eq!(node_of(&created), there);
    let done = client.wait(&created.operation, BOOT).await.unwrap();
    assert_eq!(done.state, OpState::Succeeded, "{:?}", done.error);

    let query = ConsoleQuery {
        replay_bytes: Some(1 << 20),
        ..ConsoleQuery::default()
    };
    let console = client.stream(&ops::VM_CONSOLE, path("web"), query).await;
    let (mut console, mut said) = (console.unwrap(), String::new());
    wait_for(&mut console, &mut said, "login: ").await;
    let answer = console.send(StreamChannel::Stdin, "somebody\n".into());
    answer.await.unwrap();
    wait_for(&mut console, &mut said, "Password: ").await;

    stop(&client, "web").await;
    delete(&client, "web").await;
    for mut node in nodes {
        node.stop_daemon().await.unwrap();
        assert_eq!(node.leftovers().unwrap(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows invite.delete on fake-x86_64; refuses fleet.join on fake-x86_64"]
async fn an_invite_that_is_not_good_any_more_lets_nobody_in() {
    let lab = Lab::apart(3).await;
    let (_, used) = lab.invite(HOUR).await;
    lab.join_with(1, used.clone()).await.unwrap();
    let (revoked, token) = lab.invite(HOUR).await;
    let alice = lab.alice(0).await;
    let path = roost_api::InvitePath { invite: revoked };
    let gone = alice.call(&ops::INVITE_DELETE, path, NoQuery {}, NoBody);
    gone.await.unwrap();
    let (_, expired) = lab.invite(Millis(1500)).await;
    sleep(Duration::from_secs(2)).await;
    let own = roster(&lab.nodes[2]).await.fleet_id();
    for (why, token) in [("used", used), ("revoked", token), ("expired", expired)] {
        let refused = lab.join_with(2, token).await.unwrap_err();
        let status = refused.problem().map(|problem| problem.status);
        assert_eq!(status, Some(403), "an invite that is {why}: {refused}");
    }
    assert_eq!(roster(&lab.nodes[2]).await.fleet_id(), own);
    lab.join(2).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows node.list vm.list on fake-x86_64"]
async fn a_list_names_the_node_that_is_down() {
    let mut lab = Lab::new(3).await;
    lab.offer(0, 512).await;
    lab.offer(1, 512).await;
    let alice = lab.alice(0).await;
    create(&alice, vm("web", 1024)).await.unwrap();
    let third = lab.ids[2];
    let status = async || {
        let nodes = alice.call(&ops::NODE_LIST, NoPath {}, ListQuery::default(), NoBody);
        let items = nodes.await.unwrap().items;
        let node = items.into_iter().find(|node| node.status.id == third);
        node.unwrap().status
    };
    assert_eq!(status().await.path.as_deref(), Some("direct"));
    lab.nodes[2].kill_daemon().await.unwrap();
    let down = status().await;
    assert!(!down.online);
    assert_eq!(down.path, None);
    let left = list(&alice).await;
    assert!(left.items.is_empty());
    let names: Vec<_> = left.unreachable.iter().map(|node| &node.name).collect();
    assert_eq!(names, [&name("roost-3")]);
    let away = show(&lab.alice(1).await, "web").await;
    let away = code(away);
    assert!(
        matches!(
            away,
            ProblemCode::Unreachable | ProblemCode::HostUnreachable
        ),
        "{away:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows roster.get roster.append vm.stop vm.list on fake-x86_64; refuses roster.append vm.list on fake-x86_64"]
async fn the_fleet_works_without_its_home() {
    let mut lab = Lab::new(3).await;
    lab.offer(0, 512).await;
    lab.offer(1, 512).await;
    let (two, three) = (lab.alice(1).await, lab.alice(2).await);
    create(&two, vm("web", 1024)).await.unwrap();
    let good = roster(&lab.nodes[0]).await.head().1;
    lab.nodes[0].kill_daemon().await.unwrap();

    stop(&two, "web").await;
    let refused = put_user(&two, "bob").await.unwrap_err();
    let says_why = match refused.problem() {
        Some(problem) => problem.code == ProblemCode::HomeUnreachable,
        // The client asks the home node itself.
        None => matches!(refused, ClientError::Dial(_)),
    };
    assert!(says_why, "{refused}");
    let users = &roster(&lab.nodes[1]).await;
    assert!(!users.policy().users.contains_key(&name("bob")));

    // An authority revokes the phone through a node that is still there.
    let phones = [lab.on(1, PHONE).await, lab.on(2, PHONE).await];
    for phone in &phones {
        list(phone).await;
    }
    let fleet = roster(&lab.nodes[1]).await.fleet_id();
    let revoke = Tombstone {
        fleet,
        what: Removed::Key(device(PHONE)),
        at: now(),
    };
    let revoke = AppendChange::Tombstone(Signed::sign(&revoke, &key(AUTHORITY)).unwrap());
    let local = lab.nodes[1].client().await.unwrap();
    let taken = local.call(&ops::ROSTER_APPEND, NoPath {}, NoQuery {}, revoke);
    taken.await.unwrap();
    eventually("the phone is refused everywhere", async || {
        let known = roster(&lab.nodes[2]).await.key(&device(PHONE));
        known.is_none_or(|key| key.revoked).then_some(())
    })
    .await;
    for phone in &phones {
        let query = ListQuery::default();
        let refused = phone.call(&ops::VM_LIST, NoPath {}, query, NoBody).await;
        let refused = refused.unwrap_err();
        assert!(is_turned_away(&refused), "{refused:?}");
    }

    // The old home goes on signing while nobody hears it, and somebody names a new one.
    let chain_of_two = lab.nodes[1].client().await.unwrap().chain().await.unwrap();
    let transfer = chain_of_two.transfer_home(lab.ids[1], good, now());
    let transfer = Signed::sign(&transfer, &key(AUTHORITY)).unwrap();
    let old = Hostile::seize(&lab, 0, fleet);
    let evil = chain_of_two.roster().next(
        RosterOp::RemoveNode { node: lab.ids[2] },
        now(),
        Origin::Authority,
    );
    let evil = Signed::sign(&evil, &old.key).unwrap();
    let moved = local.call(
        &ops::ROSTER_APPEND,
        NoPath {},
        NoQuery {},
        AppendChange::Change(transfer),
    );
    moved.await.unwrap();
    lab.agree(1..3).await;
    for at in 1..3 {
        let client = lab.nodes[at].client().await.unwrap();
        let change = AppendChange::Change(evil.clone());
        let ignored = client.call(&ops::ROSTER_APPEND, NoPath {}, NoQuery {}, change);
        assert!(ignored.await.unwrap_err().problem().is_some());
        let roster = roster(&lab.nodes[at]).await;
        assert_eq!(roster.home(), lab.ids[1]);
        assert!(roster.node(&lab.ids[2]).is_some());
    }
    put_user(&three, "bob").await.unwrap();

    lab.nodes[0].start_daemon().await.unwrap();
    lab.agree(0..3).await;
    let roster = roster(&lab.nodes[0]).await;
    assert_eq!(roster.home(), lab.ids[1]);
    assert!(roster.policy().users.contains_key(&name("bob")));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows node.delete on fake-x86_64; refuses fleet.transport on fake-x86_64"]
async fn a_removed_node_is_a_stranger() {
    let mut lab = Lab::new(3).await;
    let alice = lab.alice(0).await;
    let path = NodePath {
        node: NodeRef::Name(name("roost-3")),
    };
    let query = roost_api::DeleteQuery::default();
    let gone = alice.call(&ops::NODE_DELETE, path, query, NoBody).await;
    gone.unwrap();
    lab.agree(0..2).await;
    let left = roster(&lab.nodes[0]).await;
    assert!(left.node(&lab.ids[2]).is_none());
    eventually("the node knows that it is out", async || {
        let own = roster(&lab.nodes[2]).await;
        own.node(&lab.ids[2]).is_none().then_some(())
    })
    .await;
    lab.nodes[2].kill_daemon().await.unwrap();
    let hostile = Hostile::seize(&lab, 2, left.fleet_id());
    let link = hostile.link().await;
    for id in &lab.ids[..2] {
        let to = address(&left, *id);
        let target = RequestTarget::Node(*id);
        let ask = hostile.ask("GET", "/v1/vms", b"", target, None);
        let refused = send(&link, &to, &ask).await.unwrap_err();
        assert!(refused.contains("refused this endpoint"), "{refused}");
    }
    link.close().await;

    // Its own administrator can bring it back.
    lab.nodes[2].start_daemon().await.unwrap();
    lab.join(2).await;
    lab.agree(0..3).await;
}

/// The keys of a node, in the hands of somebody who writes the requests by hand.
struct Hostile {
    id: NodeId,
    fleet: FleetId,
    key: SoftwareKey,
    secret: [u8; 32],
}

/// A request that was signed for something, whoever sends it now.
#[derive(Clone)]
struct Asked {
    method: &'static str,
    path: String,
    body: Vec<u8>,
    proof: Signed<RequestProof>,
}

/// Sends the request and returns what the other node says. Fails if there is no connection.
async fn send(link: &IrohTransport, to: &NodeAddr, asked: &Asked) -> Result<(u16, Value), String> {
    let exchange = async {
        let connection = link.dialer().dial(to).await.map_err(|e| e.to_string())?;
        let mut io = connection.open().await.map_err(|e| e.to_string())?;
        let mut head = format!(
            "{} {} HTTP/1.1\r\nhost: roost\r\nconnection: close\r\nroost-proof: {}\r\n",
            asked.method,
            asked.path,
            asked.proof.to_token()
        );
        if !asked.body.is_empty() {
            let length = asked.body.len();
            head += &format!("content-type: application/json\r\ncontent-length: {length}\r\n");
        }
        head += "\r\n";
        let request = [head.as_bytes(), &asked.body].concat();
        io.write_all(&request).await.map_err(|e| e.to_string())?;
        let mut reply = Vec::new();
        io.read_to_end(&mut reply)
            .await
            .map_err(|e| e.to_string())?;
        let reply = String::from_utf8(reply).map_err(|e| e.to_string())?;
        let status = reply.split(' ').nth(1).ok_or("no status")?.parse();
        let (_, body) = reply.split_once("\r\n\r\n").ok_or("no body")?;
        let body = serde_json::from_str(body).unwrap_or(Value::Null);
        Ok((status.map_err(|_| "a strange status")?, body))
    };
    let reply = timeout(PATIENCE, exchange).await;
    reply.unwrap_or_else(|_| Err("no answer".into()))
}

impl Hostile {
    /// Takes the keys of a node whose daemon does not run.
    fn seize(lab: &Lab, at: usize, fleet: FleetId) -> Self {
        let keys = lab.nodes[at].state_dir().join("daemon");
        let key = fs::read_to_string(keys.join("node.key")).unwrap();
        let secret = fs::read(keys.join("transport.key")).unwrap();
        Self {
            id: lab.ids[at],
            fleet,
            key: SoftwareKey::from_pem(&key).unwrap(),
            secret: secret.try_into().unwrap(),
        }
    }

    /// By its id, or by the key of its connection if nobody believed what it said.
    fn is_named_in(&self, record: &AuditRecord) -> bool {
        let link = Blake3::new(endpoint_key(&self.secret)).to_string();
        let text = serde_json::to_string(record).unwrap();
        text.contains(&self.id.to_string()) || text.contains(&link)
    }

    async fn link(&self) -> IrohTransport {
        let config = IrohConfig {
            key: self.secret.into(),
            relays: Vec::new(),
            paths: PathPolicy::Any,
            bind: Some("127.0.0.1:0".parse().unwrap()),
        };
        let link = IrohTransport::bind(config, Arc::new(NoHello), None);
        link.await.unwrap()
    }

    fn ask(
        &self,
        method: &'static str,
        path: &str,
        body: &[u8],
        target: RequestTarget,
        on_behalf: Option<ChannelPrincipal>,
    ) -> Asked {
        let signer = SignerId::Node(self.id);
        signed(
            self.fleet, signer, &self.key, method, path, body, target, on_behalf,
        )
    }

    fn post(&self, path: &str, body: &impl Serialize, to: NodeId) -> Asked {
        let body = serde_json::to_vec(body).unwrap();
        self.ask("POST", path, &body, RequestTarget::Node(to), None)
    }
}

#[allow(clippy::too_many_arguments)]
fn signed(
    fleet: FleetId,
    signer: SignerId,
    key: &SoftwareKey,
    method: &'static str,
    path: &str,
    body: &[u8],
    target: RequestTarget,
    on_behalf: Option<ChannelPrincipal>,
) -> Asked {
    let headers: &[(&str, &[u8])] = if body.is_empty() {
        &[]
    } else {
        &[("content-type", b"application/json")]
    };
    let at = now();
    let proof = RequestProof {
        fleet,
        signer,
        on_behalf,
        target,
        method: method.into(),
        path_and_query: path.into(),
        headers: headers_digest(headers),
        body: BodyDigest::of(body),
        nonce: unique(),
        iat: at,
        exp: at.after(Millis(60_000)),
    };
    Asked {
        method,
        path: path.into(),
        body: body.into(),
        proof: Signed::sign(&proof, key).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "e2e; shows access.authorization audit.list on fake-x86_64; refuses roster.append node.put vm.get vm.stop vm.delete vm.list on fake-x86_64"]
async fn a_hostile_member_gets_nothing_that_is_not_its_own() {
    let mut lab = Lab::new(3).await;
    lab.offer(0, 512).await;
    let alice = lab.alice(0).await;
    let mut web = vm("web", 1024);
    web.spec.placement.target = PlacementTarget::Node(name("roost-2"));
    create(&alice, web).await.unwrap();
    let web = show(&alice, "web").await.unwrap();
    let web: VmId = web.metadata.id.parse().unwrap();

    lab.nodes[2].kill_daemon().await.unwrap();
    let known = roster(&lab.nodes[0]).await;
    let head = known.head();
    let hostile = Hostile::seize(&lab, 2, known.fleet_id());
    let link = hostile.link().await;
    let (home, victim) = (lab.ids[0], lab.ids[1]);
    let to = |node| address(&known, node);
    let tries = async |node: NodeId, op: &str| -> u32 {
        let at = lab.ids.iter().position(|id| *id == node).unwrap();
        let refusals = lab.refusals(at).await;
        let its_own = refusals.iter().filter(|record| {
            record.op == op && (op == ops::ROSTER_APPEND.spec.id || hostile.is_named_in(record))
        });
        its_own.map(|record| record.count).sum()
    };
    let refused = async |what: &str, op: &str, node: NodeId, asked: &Asked| {
        let before = tries(node, op).await;
        let (status, reply) = send(&link, &to(node), asked).await.unwrap();
        assert!(
            matches!(status, 401 | 403 | 404),
            "{what}: {status} {reply}"
        );
        assert!(serde_json::from_value::<Problem>(reply).is_ok(), "{what}");
        // Repetitions are only counted, and written down a little later.
        eventually(&format!("the log has {what} of {op}"), async || {
            (tries(node, op).await == before + 1).then_some(())
        })
        .await;
    };

    // It is a member, so it may ask, and it hears what every member hears.
    let sync = |changes| RosterSync {
        head: RosterHead {
            epoch: head.0,
            seq: head.1,
            head: head.2,
        },
        changes,
        tombstones: Vec::new(),
    };
    let asked = hostile.post("/v1/node/roster", &sync(Vec::new()), victim);
    let (status, _) = send(&link, &to(victim), &asked).await.unwrap();
    assert_eq!(status, 200);

    // It is not the home node, and cannot move itself to another pool or anybody out.
    for op in [
        RosterOp::SetNode {
            node: hostile.id,
            name: name("roost-3"),
            labels: Labels::default(),
            pools: [name("trusted")].into(),
            explicit_only: false,
            managed_by: None,
        },
        RosterOp::TransferHome { node: hostile.id },
        RosterOp::RemoveNode { node: victim },
    ] {
        let change = known.next(op, now(), Origin::Authority);
        let change = Signed::sign(&change, &hostile.key).unwrap();
        let asked = hostile.post("/v1/node/roster", &sync(vec![change.clone()]), victim);
        let (_, page) = send(&link, &to(victim), &asked).await.unwrap();
        let page: RosterPage = serde_json::from_value(page).unwrap();
        assert_eq!(page.head, head.2);
        let append = AppendChange::Change(change);
        let asked = hostile.post("/v1/fleet/roster", &append, home);
        refused("a change", ops::ROSTER_APPEND.spec.id, home, &asked).await;
    }
    let put = json!({ "spec": { "pools": ["trusted"], "explicitOnly": false } });
    let put = serde_json::to_vec(&put).unwrap();
    let on_itself = format!("/v1/nodes/{}", hostile.id);
    let target = RequestTarget::Node(home);
    let root = || {
        Some(ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        })
    };
    for speaker in [None, root()] {
        let asked = hostile.ask("PUT", &on_itself, &put, target.clone(), speaker);
        refused("another pool", ops::NODE_PUT.spec.id, home, &asked).await;
    }

    // It speaks for its own users and guests, and never for those of another node.
    let path = format!("/v1/vms/{web}/stop");
    let target = RequestTarget::Node(victim);
    let asked = hostile.ask("POST", &path, b"", target.clone(), root());
    refused("root of another node", ops::VM_STOP.spec.id, victim, &asked).await;
    let members = roster(&lab.nodes[0]).await;
    let owner = creator(&members, "alice");
    let project = members
        .policy()
        .unique(PolicyKind::Project, &name("default"));
    let guest = ChannelPrincipal::Workload(WorkloadId {
        vm: web,
        node: victim,
        incarnation: Incarnation::new(now(), [1; 10]),
        project: project.unwrap(),
        chain: OwnerChain::new(owner, web, victim),
    });
    let asked = hostile.ask("POST", &path, b"", target.clone(), Some(guest));
    refused(
        "a guest of another node",
        ops::VM_STOP.spec.id,
        victim,
        &asked,
    )
    .await;
    let alice_here = ChannelPrincipal::LocalUser {
        uid: 1000,
        user: name("alice"),
    };
    let asked = hostile.ask("POST", &path, b"", target, Some(alice_here));
    refused(
        "a user that nobody mapped",
        ops::VM_STOP.spec.id,
        victim,
        &asked,
    )
    .await;

    // A proof is good for one request, on one node, from whoever it names.
    let laptop = |path: &str, target| {
        let key = key(LAPTOP);
        signed(
            known.fleet_id(),
            device(LAPTOP),
            &key,
            "GET",
            path,
            b"",
            target,
            None,
        )
    };
    let of_web = format!("/v1/vms/{web}");
    let get = laptop(&of_web, RequestTarget::Node(hostile.id));
    refused(
        "a proof for another node",
        ops::VM_GET.spec.id,
        victim,
        &get,
    )
    .await;
    let get = laptop(&of_web, RequestTarget::Node(victim));
    let delete = Asked {
        method: "DELETE",
        ..get
    };
    refused(
        "a GET that became a DELETE",
        ops::VM_DELETE.spec.id,
        victim,
        &delete,
    )
    .await;
    let fanout = laptop("/v1/vms", RequestTarget::Fanout { via: home });
    refused(
        "the fan-out of the home node",
        ops::VM_LIST.spec.id,
        victim,
        &fanout,
    )
    .await;

    // The caller asked the home node to place this.
    let request = vm("db", 256);
    let body = serde_json::to_vec(&request).unwrap();
    let place = signed(
        known.fleet_id(),
        device(LAPTOP),
        &key(LAPTOP),
        "POST",
        "/v1/vms",
        &body,
        RequestTarget::Place {
            via: home,
            nodes: vec![home, victim, hostile.id],
        },
        None,
    );
    let reserve = json!({
        "vm": request.id.unwrap(),
        "create": roost_types::Bytes64(body),
        "evidence": {
            "proof": place.proof,
            "headers": [["content-type", "application/json"]],
            "lease": null,
        },
        "manager": null,
    });
    let asked = hostile.post("/v1/node/reserve", &reserve, victim);
    refused(
        "the placement of the home node",
        ops::NODERPC_RESERVE.spec.id,
        victim,
        &asked,
    )
    .await;

    // Nothing has changed.
    assert_eq!(roster(&lab.nodes[1]).await.head(), head);
    let still = show(&alice, "web").await.unwrap();
    assert_eq!(still.status.phase, VmPhase::Running);
    assert_eq!(list(&alice).await.items.len(), 1);
    link.close().await;
}
