//! Two nodes decide about a move. `home` is the source of some of these moves and the destination of
//! the others, where the test speaks for the source `attic`.

use bytes::Bytes;
use http::{Request, StatusCode};
use roost_api::{
    AuditRecord, MoveVm, NodeRef, Problem, ProblemCode, StreamChannel, SwitchBackend, Verdict, Vm,
    ops,
};
use roost_auth::{
    BodyDigest, BuiltinRole, ChannelPrincipal, DenyCode, PolicySpec, Principal, Privilege,
    RequestProof, RequestTarget, RoleSpec, Signed, Signer as _, Subject, Target, TokenRole,
    TokenSpec, Use,
};
use roost_service::{moving::Move, testing::key};
use roost_transport::ApiStream;
use roost_types::{Blake3, NodeId, OperationId, VmId, VmRef};
use serde_json::{Value, json};

use crate::{
    permits::permit_also,
    streams::open,
    world::{ATTIC, Answer, CI, CONVERGER, Caller, World, acl, code, name, request, user},
};

const KAY: Caller = Caller::Keyless;
/// Has no rights in the project `lab` but those that a test gives him.
const OSCAR: Caller = Caller::ForeignOperator;

fn role(privileges: impl IntoIterator<Item = Privilege>) -> PolicySpec {
    PolicySpec::Role(RoleSpec {
        privileges: privileges.into_iter().collect(),
        ..RoleSpec::default()
    })
}

/// Oscar may move any VM of the project `lab`, as far as no node is asked.
fn let_oscar_move(world: &World) {
    let mover = [
        Privilege::VmConfigure,
        Privilege::VmPower,
        Privilege::VmCreate,
        Privilege::NetworkUse,
    ];
    world.fleet.put("mover", &role(mover));
    let entry = acl("/projects/lab", user("oscar"), "mover");
    world.fleet.put("oscar-moves", &entry);
    let host = [Privilege::NodeTarget, Privilege::StorageUse];
    world.fleet.put("host", &role(host));
}

/// Only on paper, which takes the same rights.
fn to(node: NodeId) -> MoveVm {
    MoveVm {
        to: NodeRef::Id(node),
        switch_backend: None,
        dry_run: true,
        cancel: false,
    }
}

/// `web` with a disk, so that a move also needs a pool.
async fn web(world: &World) -> Vm {
    let disk = json!({ "source": "blank", "size": 1 });
    let spec = json!({ "disks": { "data": disk }, "protected": false });
    let created = world.create_as(Caller::Root, "web", &spec).await;
    assert!(created.status.is_success(), "{}", created.body);
    world.idle(&world.vm_named("web").await).await
}

fn post(path: &str, body: &MoveVm) -> Request<Bytes> {
    request("POST", path, &serde_json::to_value(body).unwrap())
}

async fn ask(world: &World, caller: Caller, vm: &str, body: &MoveVm) -> Answer {
    let request = post(&format!("/v1/vms/{vm}/move?project=lab"), body);
    world.ask(caller, ops::VM_MOVE.spec, request).await
}

/// The VM `shop` in the project `lab`, which `attic` has and wants to give to `home`.
struct Offered {
    vm: VmId,
    plan: Move,
    definition: Value,
}

impl Offered {
    async fn new(world: &World) -> Self {
        let web = web(world).await;
        let vms = world.deps.late.vms().unwrap();
        let known = VmRef::Name(name("web"));
        let target = vms.target(&known, &name("lab")).await.unwrap();
        let there = Target::new_vm(name("lab"), world.attic);
        let uses = [(Privilege::VmPower, &target), (Privilege::VmCreate, &there)];
        let uses = uses.map(|(privilege, target)| Use { privilege, target });
        let permit = permit_also(world, ops::VM_MOVE.spec, &target, &uses);
        let seen = &web.metadata.resource_version;
        let source = vms.source().unwrap();
        let like_web = source.inspect(&permit, world.attic, seen, None).await;
        let vm = VmId::new(world.deps.clock.now(), rand::random());
        Self {
            vm,
            plan: Move {
                switch_backend: None,
                operation: OperationId::new(world.deps.clock.now(), rand::random()),
                vm,
                from: world.attic,
                to: world.me(),
                source: world.record(vm, name("shop"), &key(ATTIC)),
            },
            definition: like_web.unwrap().definition.unwrap(),
        }
    }

    fn path(&self) -> String {
        format!("/v1/vms/{}/move", self.vm)
    }

    /// What `home` answers to `attic`, after the caller has signed this for `attic`.
    async fn bring(
        &self,
        world: &World,
        caller: Caller,
        request: &Request<Bytes>,
        forge: impl FnOnce(&mut RequestProof),
    ) -> Result<Vec<String>, Problem> {
        let mut proof = world.proof(caller.signer().unwrap(), ops::VM_MOVE.spec, request);
        proof.target = RequestTarget::Node(world.attic);
        forge(&mut proof);
        let offer = json!({ "Offer": {
            "plan": self.plan,
            "definition": self.definition,
            "evidence": {
                "proof": Signed::sign(&proof, &caller.key().unwrap()).unwrap(),
                "headers": [],
                "body": request.body().to_vec(),
            },
        } });
        let web = world.vm_named("web").await;
        let opened = open(world, Caller::Node, ops::NODERPC_MOVE.spec, &web).await;
        let mut stream = opened.unwrap();
        say(&mut stream, &offer).await;
        let answer = hear(&mut stream).await;
        // One move at a time comes in, and this one is over when the node has nothing more to say.
        while let Ok(Some(_)) = stream.recv().await {}
        serde_json::from_value(answer).unwrap()
    }

    async fn ask(&self, world: &World, caller: Caller) -> Result<Vec<String>, Problem> {
        let request = post(&self.path(), &to(world.me()));
        self.bring(world, caller, &request, |_| {}).await
    }

    /// What somebody at the source asks, who has no key. So `attic` signs for them.
    async fn ask_for(&self, world: &World, whom: ChannelPrincipal) -> Result<Vec<String>, Problem> {
        let request = post(&self.path(), &to(world.me()));
        let for_them = |proof: &mut RequestProof| proof.on_behalf = Some(whom);
        self.bring(world, Caller::Node, &request, for_them).await
    }
}

async fn say(stream: &mut ApiStream, document: &Value) {
    let document = document.to_string();
    let length = (document.len() as u64).to_be_bytes();
    let length = Bytes::copy_from_slice(&length);
    stream.send(StreamChannel::Control, length).await.unwrap();
    stream
        .send(StreamChannel::Stdout, document.into())
        .await
        .unwrap();
}

async fn hear(stream: &mut ApiStream) -> Value {
    let (_, length) = stream.recv().await.unwrap().unwrap();
    let length = u64::from_be_bytes(length.as_ref().try_into().unwrap());
    let mut document = Vec::new();
    while (document.len() as u64) < length {
        document.extend(stream.recv().await.unwrap().unwrap().1);
    }
    serde_json::from_slice(&document).unwrap()
}

/// What the audit log of `home` says about the moves of this caller.
async fn decided(world: &World, by: impl Fn(&Principal) -> bool) -> Vec<AuditRecord> {
    let log = world.audit().await.into_iter();
    log.filter(|record| record.op == "vm.move" && record.principal.as_ref().is_some_and(&by))
        .collect()
}

fn is_user(name: &str) -> impl Fn(&Principal) -> bool {
    move |principal| matches!(principal, Principal::User { user, .. } if user.as_str() == name)
}

#[tokio::test(flavor = "multi_thread")]
async fn rights_on_one_node_move_a_vm_to_that_node_only() {
    let world = World::new().await;
    web(&world).await;
    let cellar = world.fleet.add_node("cellar", 3);
    let_oscar_move(&world);
    let on_attic = acl("/nodes/attic", user("oscar"), "host");
    world.fleet.put("oscar-attic", &on_attic);

    let allowed = ask(&world, OSCAR, "web", &to(world.attic)).await;
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.body);
    let denied = ask(&world, OSCAR, "web", &to(cellar)).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    let detail = "node.target on /nodes/cellar is not allowed";
    assert_eq!(denied.body["detail"], detail);

    // He may use the disks of `attic`, which says nothing about those of another node.
    world.fleet.put("runner", &role([Privilege::NodeTarget]));
    let on_cellar = acl("/nodes/cellar", user("oscar"), "runner");
    world.fleet.put("oscar-cellar", &on_cellar);
    let denied = ask(&world, OSCAR, "web", &to(cellar)).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    let detail = "storage.use on /storage/default is not allowed";
    assert_eq!(denied.body["detail"], detail);
}

/// Its roster can be newer than that of the source, which has allowed the move or it would not ask.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_refuses_a_move_that_its_source_allows() {
    let world = World::new().await;
    let offered = Offered::new(&world).await;
    offered.ask(&world, KAY).await.unwrap();
    let log = decided(&world, is_user("kay")).await;
    let [allowed] = &log[..] else {
        panic!("{log:?}")
    };
    assert!(allowed.is_allowed() && allowed.node == world.me());
    assert_eq!(allowed.target, format!("/vms/{}", offered.vm));

    for (index, missing) in [
        (0, Privilege::VmPower),
        (1, Privilege::VmCreate),
        (2, Privilege::NodeTarget),
        (3, Privilege::StorageUse),
        (4, Privilege::NetworkUse),
    ] {
        let mut rights = BuiltinRole::Operator.privileges();
        rights.remove(&missing);
        world.fleet.put("keyless", &role(rights));
        let problem = offered.ask(&world, KAY).await.unwrap_err();
        assert_eq!(problem.code, ProblemCode::Forbidden, "{problem}");
        assert!(problem.detail.starts_with(missing.key()), "{problem}");
        let last = decided(&world, is_user("kay")).await.pop().unwrap();
        let code = DenyCode::UseDenied { index };
        assert_eq!(last.verdict, Verdict::Deny { code }, "{missing}");
    }
}

/// Rights on the node where the VM is do not bring it here.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_looks_for_rights_on_itself() {
    let world = World::new().await;
    let offered = Offered::new(&world).await;
    let_oscar_move(&world);
    let on = |node: &str| acl(&format!("/nodes/{node}"), user("oscar"), "host");
    world.fleet.put("oscar-host", &on("attic"));
    let problem = offered.ask(&world, OSCAR).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Forbidden);
    assert_eq!(problem.detail, "node.target on /nodes/home is not allowed");
    world.fleet.put("oscar-host", &on("home"));
    offered.ask(&world, OSCAR).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_destination_takes_only_the_request_for_this_move() {
    let world = World::new().await;
    let offered = Offered::new(&world).await;
    let admin = Caller::Admin;
    let (path, here) = (offered.path(), to(world.me()));
    let cancel = MoveVm {
        cancel: true,
        dry_run: false,
        ..here.clone()
    };
    let other = VmId::new(world.deps.clock.now(), rand::random());
    for (why, request) in [
        ("to another node", post(&path, &to(world.attic))),
        ("to give the move up", post(&path, &cancel)),
        (
            "of another VM",
            post(&format!("/v1/vms/{other}/move"), &here),
        ),
        (
            "for another operation",
            post(&format!("/v1/vms/{}/restart", offered.vm), &here),
        ),
        (
            "of another name",
            post("/v1/vms/web/move?project=lab", &here),
        ),
        (
            "in another project",
            post("/v1/vms/shop/move?project=yard", &here),
        ),
        ("in the default project", post("/v1/vms/shop/move", &here)),
    ] {
        let problem = offered.bring(&world, admin, &request, |_| {}).await;
        let problem = problem.expect_err(why);
        assert_eq!(problem.code, ProblemCode::Unauthenticated, "{why}");
    }

    let good = post(&path, &here);
    let me = world.me();
    let for_this_node = |proof: &mut RequestProof| proof.target = RequestTarget::Node(me);
    let changed_since =
        |proof: &mut RequestProof| proof.body = BodyDigest::Blake3(Blake3::of(b"{}"));
    let forgeries: [&dyn Fn(&mut RequestProof); 2] = [&for_this_node, &changed_since];
    for forge in forgeries {
        let refused = offered.bring(&world, admin, &good, forge).await;
        assert_eq!(refused.unwrap_err().code, ProblemCode::Unauthenticated);
    }

    let by_name = post("/v1/vms/shop/move?project=lab", &here);
    let brought = offered.bring(&world, admin, &by_name, |_| {}).await;
    brought.unwrap();

    let once = |proof: &mut RequestProof| proof.nonce = [7; 16];
    offered.bring(&world, admin, &good, once).await.unwrap();
    let again = offered.bring(&world, admin, &good, once).await;
    assert_eq!(again.unwrap_err().code, ProblemCode::Unauthenticated);

    let log = decided(&world, is_user("alice")).await;
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log.iter().all(AuditRecord::is_allowed), "{log:?}");
}

/// It adds a right to those that a move takes, and the node that brings the VM cannot hide it.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_takes_a_switch_of_the_backend_only_from_whoever_may_ask_for_it() {
    let world = World::new().await;
    let mut offered = Offered::new(&world).await;
    let switch = Some(SwitchBackend {
        to: "vz".parse().unwrap(),
        reset_efi: true,
    });
    offered.plan.switch_backend.clone_from(&switch);
    let other = MoveVm {
        switch_backend: switch,
        ..to(world.me())
    };
    let request = post(&offered.path(), &other);
    let problem = offered.bring(&world, KAY, &request, |_| {}).await;
    let detail = format!("vm.credentials on /vms/{} is not allowed", offered.vm);
    assert_eq!(problem.unwrap_err().detail, detail);
    let last = decided(&world, is_user("kay")).await.pop().unwrap();
    let code = DenyCode::UseDenied { index: 3 };
    assert_eq!(last.verdict, Verdict::Deny { code });

    // Nobody who only signed for a move has asked for what this plan says.
    let problem = offered.ask(&world, KAY).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Invalid, "{problem}");
}

/// Also when the destination has left the fleet, since nothing else frees the VM then.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_stop_a_vm_may_give_its_move_up() {
    let world = World::new().await;
    web(&world).await;
    let gone = MoveVm {
        cancel: true,
        dry_run: false,
        ..to(NodeId::new([9; 16]))
    };
    let may = |rights: &[Privilege]| {
        world.fleet.put("some", &role(rights.iter().copied()));
        let entry = acl("/projects/lab", user("oscar"), "some");
        world.fleet.put("oscar-some", &entry);
    };
    may(&[Privilege::VmConfigure]);
    let denied = ask(&world, OSCAR, "web", &gone).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    let last = decided(&world, is_user("oscar")).await.pop().unwrap();
    let code = DenyCode::UseDenied { index: 0 };
    assert_eq!(last.verdict, Verdict::Deny { code });

    may(&[Privilege::VmConfigure, Privilege::VmPower]);
    let allowed = ask(&world, OSCAR, "web", &gone).await;
    let detail = "there is no move left to cancel";
    assert_eq!(allowed.body["detail"], detail, "{}", allowed.body);
}

/// A node proves its connection, and a service its account. Neither is somebody who moves a VM.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_person_or_a_token_moves_a_vm() {
    let world = World::new().await;
    let offered = Offered::new(&world).await;
    let problem = offered.ask(&world, Caller::Node).await.unwrap_err();
    let converger = Subject::Service {
        name: name("nix"),
        node: name("home"),
    };
    let entry = acl("/projects/lab", converger, "operator");
    world.fleet.put("converger", &entry);
    let answer = ask(&world, Caller::Service, "web", &to(world.attic)).await;
    let converger = ChannelPrincipal::LocalAdmin {
        uid: CONVERGER,
        manifest: Some(name("nix")),
    };
    let for_a_service = offered.ask_for(&world, converger).await.unwrap_err();
    let detail = "only a person or a token can move a VM";
    for problem in [problem, for_a_service] {
        assert_eq!(problem.code, ProblemCode::Forbidden);
        assert_eq!(problem.detail, detail);
    }
    assert_eq!(code(&answer.body), Some(ProblemCode::Forbidden));
    assert_eq!(answer.body["detail"], detail);
    let log = decided(&world, |_| true).await;
    assert_eq!(log.len(), 3, "{log:?}");
    for record in log {
        let code = DenyCode::NoRole;
        assert_eq!(record.verdict, Verdict::Deny { code });
    }
}

/// They have the rights that this node gives them, whoever signs for them.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_decides_about_whoever_asked_at_the_source() {
    let world = World::new().await;
    let offered = Offered::new(&world).await;
    let ask_for_root = async || {
        let root = ChannelPrincipal::LocalAdmin {
            uid: 0,
            manifest: None,
        };
        let answer = offered.ask_for(&world, root).await;
        let is_root = |who: &Principal| matches!(who, Principal::LocalAdmin { node, uid: 0, .. } if *node == world.attic);
        (answer, decided(&world, is_root).await.pop().unwrap())
    };
    let (denied, record) = ask_for_root().await;
    assert_eq!(denied.unwrap_err().code, ProblemCode::Forbidden);
    assert!(!record.is_allowed(), "{record:?}");
    // Only root of the home node administers all of them.
    world.fleet.move_home(world.attic);
    let (allowed, record) = ask_for_root().await;
    allowed.unwrap();
    assert!(record.is_allowed(), "{record:?}");

    // It is alice's, who may do everything. The token may only look.
    let problem = offered.ask(&world, Caller::Token).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Forbidden, "{problem}");
    let is_token = |who: &Principal| matches!(who, Principal::Token { .. });
    let log = decided(&world, is_token).await;
    assert!(log.len() == 1 && !log[0].is_allowed(), "{log:?}");

    let operator = TokenRole {
        path: "/".parse().unwrap(),
        role: name("operator"),
        propagate: true,
    };
    let token = PolicySpec::Token(TokenSpec {
        owner: name("alice"),
        public_key: key(CI).public(),
        roles: vec![operator],
        expires_at: None,
    });
    world.fleet.put("ci", &token);
    offered.ask(&world, Caller::Token).await.unwrap();
    let record = decided(&world, is_token).await.pop().unwrap();
    assert!(record.is_allowed(), "{record:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_may_not_change_a_vm_does_not_learn_which_nodes_there_are() {
    let world = World::new().await;
    web(&world).await;
    let ask = async |node: &str| {
        let there = MoveVm {
            to: NodeRef::Name(name(node)),
            ..to(world.attic)
        };
        let mut answer = ask(&world, OSCAR, "web", &there).await;
        answer.body["requestId"] = Value::Null;
        (answer.status, answer.body)
    };
    let hidden = ask("attic").await;
    assert_eq!(hidden.0, StatusCode::FORBIDDEN, "{}", hidden.1);
    assert_eq!(ask("nowhere").await, hidden);
}
