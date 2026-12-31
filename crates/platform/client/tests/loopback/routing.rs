//! Which node a request goes to, and what its proof allows there.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use roost_api::{
    CreateVm, DeleteVmQuery, ListQuery, NoBody, NoPath, NoQuery, ProblemCode, ProjectQuery,
    PutQuery, PutRequest,
    ops::{
        FLEET_GET, IMAGE_DELETE, NODE_SETTINGS_GET, USER_PUT, VERSION_GET, VM_CREATE, VM_DELETE,
        VM_GET, VM_LIST, WHOAMI_GET,
    },
};
use roost_auth::{BodyDigest, NodeRef, RequestTarget, UserSpec};
use roost_client::{Client, ClientError, ConnectOptions, Context, RequestSigner};
use roost_fleet_core::NodeAddr;
use roost_spec::PlacementTarget;
use roost_transport::{Connection, DialError, Dialer, MemoryTransport, PathInfo};
use roost_types::{Blake3, Sha256};

use crate::{
    fleet::{Answer, Fleet, addr, misdirected, name, node, now, ok, problem, status},
    objects::{by_id, by_name, code, created, plan, vm, vm_id},
};

fn no_project() -> ProjectQuery {
    ProjectQuery::default()
}

fn a_user() -> PutRequest<UserSpec> {
    PutRequest {
        labels: Default::default(),
        spec: UserSpec {
            display_name: "Ana".into(),
            disabled: false,
            local_uids: Default::default(),
        },
    }
}

#[tokio::test]
async fn a_local_operation_goes_to_the_first_node_that_answers() {
    let fleet = Fleet::default();
    fleet.start(2, |_| ok(&serde_json::json!([])));
    let client = fleet.client([1, 2]);
    for _ in 0..2 {
        // The reply is not a fleet, but the request was made.
        let reply = client.call(&FLEET_GET, NoPath {}, NoQuery {}, NoBody).await;
        assert!(matches!(reply, Err(ClientError::Reply(_))));
    }
    let seen = fleet.seen();
    assert_eq!(seen.len(), 2);
    for request in &seen {
        assert_eq!(request.target(), &RequestTarget::Node(node(2)));
        let proof = request.proof.as_ref().unwrap();
        assert_eq!(proof.body, BodyDigest::Empty);
        assert!(proof.on_behalf.is_none());
        assert!(proof.exp > proof.iat && proof.iat <= now());
    }
    let nonce = |n: usize| seen[n].proof.as_ref().unwrap().nonce;
    assert_ne!(nonce(0), nonce(1));
    assert_eq!(client.path(&node(2)), Some(PathInfo::Local));
    assert_eq!(client.path(&node(1)), None);
}

#[tokio::test]
async fn another_node_takes_over_when_the_first_one_is_lost() {
    let fleet = Fleet::default();
    fleet.start(1, |_| ok(&NoBody));
    fleet.start(2, |_| ok(&NoBody));
    let client = fleet.client([1, 2]);
    let ask = || client.call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody);
    ask().await.unwrap_err();
    fleet.transport.disconnect(&node(1));
    ask().await.unwrap_err();
    let nodes: Vec<_> = fleet.trace().into_iter().map(|(node, _)| node).collect();
    assert_eq!(nodes, [node(1), node(2)]);
}

#[tokio::test]
async fn a_node_that_was_asked_for_is_never_replaced() {
    let fleet = Fleet::default();
    fleet.start(1, |_| ok(&NoBody));
    let options = ConnectOptions {
        node: Some(node(2)),
        ..ConnectOptions::default()
    };
    let client = fleet.client_with([1, 2], options);
    let error = client
        .call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody)
        .await;
    assert!(matches!(error, Err(ClientError::Dial(_))));
    assert!(fleet.seen().is_empty());
}

#[tokio::test]
async fn a_node_that_takes_only_vms_which_name_it_is_not_asked_unless_chosen() {
    let fleet = Fleet::default();
    for n in [1, 2] {
        fleet.start(n, |_| problem(ProblemCode::Forbidden));
    }
    let mut context = fleet.context([1, 2]);
    context.members[0].explicit_only = true;
    let whoami = async |context: &Context, node| {
        let options = ConnectOptions {
            node,
            ..ConnectOptions::default()
        };
        let client = fleet.client_of(context.clone(), options);
        let before = fleet.seen().len();
        let answer = client.call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody);
        let error = answer.await.unwrap_err();
        let asked: Vec<_> = (fleet.trace().split_off(before).into_iter())
            .map(|(node, _)| node)
            .collect();
        (asked, error)
    };
    assert_eq!(whoami(&context, None).await.0, [node(2)]);
    assert_eq!(whoami(&context, Some(node(1))).await.0, [node(1)]);
    // Whoever holds the roster is trusted with more than that.
    context.home = Some(node(1));
    assert_eq!(whoami(&context, None).await.0, [node(1)]);

    context.home = None;
    fleet.transport.disconnect(&node(2));
    let (asked, error) = whoami(&context, None).await;
    assert!(asked.is_empty() && matches!(error, ClientError::Dial(_)));
    context.members[1].explicit_only = true;
    let (asked, error) = whoami(&context, None).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert!(error.to_string().contains("--via"), "{error}");
}

#[tokio::test]
async fn a_public_operation_is_not_signed() {
    let fleet = Fleet::default();
    fleet.start(1, |_| {
        ok(&serde_json::json!({ "version": "1", "api": "v1" }))
    });
    let client = fleet.client([1]);
    client
        .call(&VERSION_GET, NoPath {}, NoQuery {}, NoBody)
        .await
        .unwrap();
    assert!(fleet.seen()[0].proof.is_none());
}

#[tokio::test]
async fn a_change_of_policy_finds_the_home_node_and_remembers_it() {
    let fleet = Fleet::default();
    fleet.start(1, |_| misdirected(node(2)));
    fleet.start(2, |_| problem(ProblemCode::Forbidden));
    let options = ConnectOptions {
        manager: Some(name("nix").into()),
        ..ConnectOptions::default()
    };
    let client = fleet.client_with([1, 2], options).if_match("v7").unwrap();
    let query = PutQuery {
        dry_run: true,
        ..PutQuery::default()
    };
    let path = roost_api::NamePath { name: name("ana") };
    let error = client
        .call(&USER_PUT, path, query, a_user())
        .await
        .unwrap_err();
    assert_eq!(code(&error), Some(ProblemCode::Forbidden));

    let seen = fleet.seen();
    assert_eq!(seen.len(), 2);
    for (request, n) in seen.iter().zip([1, 2]) {
        assert_eq!(
            (request.node, request.target()),
            (node(n), &RequestTarget::Node(node(n)))
        );
        assert_eq!(request.method, "PUT");
        assert_eq!(
            request.path,
            "/v1/access/users/ana?dryRun=true&force=false&adopt=false&release=false"
        );
        assert_eq!(request.headers["roost-manager"], "nix");
        assert_eq!(request.headers["if-match"], "\"v7\"");
        assert_eq!(request.headers["content-type"], "application/json");
        let digest = BodyDigest::Blake3(Blake3::of(&request.body));
        assert_eq!(request.proof.as_ref().unwrap().body, digest);
    }
}

#[tokio::test]
async fn a_change_says_that_the_home_node_is_away() {
    let fleet = Fleet::default();
    fleet.start(1, |_| misdirected(node(2)));
    fleet.start(2, |_| problem(ProblemCode::Forbidden));
    let client = fleet.client([1, 2]);
    let change = async || {
        let path = roost_api::NamePath { name: name("ana") };
        let change = client.call(&USER_PUT, path, PutQuery::default(), a_user());
        change.await.unwrap_err()
    };
    assert_eq!(code(&change().await), Some(ProblemCode::Forbidden));
    fleet.transport.disconnect(&node(2));
    // The client goes to the home that it knows, and after that has to ask again who it is.
    for _ in 0..2 {
        assert_eq!(code(&change().await), Some(ProblemCode::HomeUnreachable));
    }
}

#[tokio::test]
async fn the_manager_can_be_chosen_after_connecting() {
    let fleet = Fleet::default();
    fleet.start(1, |_| problem(ProblemCode::Forbidden));
    let options = ConnectOptions {
        manager: Some(name("nix").into()),
        ..ConnectOptions::default()
    };
    let nix = fleet.client_with([1], options);
    let cli = nix.managed_by(name("cli").into());
    for (client, manager) in [(&nix, "nix"), (&cli, "cli")] {
        let path = roost_api::NamePath { name: name("ana") };
        let put = client.call(&USER_PUT, path, PutQuery::default(), a_user());
        put.await.unwrap_err();
        let last = fleet.seen().pop().unwrap();
        assert_eq!(last.headers["roost-manager"], manager);
    }
}

#[tokio::test]
async fn a_request_for_a_vm_follows_it_and_then_goes_straight_there() {
    let fleet = Fleet::default();
    let host = vm(vm_id(1), &name("web"), node(2));
    fleet.start(1, |_| misdirected(node(2)));
    fleet.start(2, move |_| ok(&host));
    let client = fleet.client([1, 2]);
    for _ in 0..2 {
        client
            .call(&VM_GET, by_name("web"), no_project(), NoBody)
            .await
            .unwrap();
    }
    let nodes: Vec<_> = fleet.trace().into_iter().map(|(node, _)| node).collect();
    assert_eq!(nodes, [node(1), node(2), node(2)]);
}

#[tokio::test]
async fn a_vm_that_was_created_again_elsewhere_is_found_again() {
    let fleet = Fleet::default();
    let there = vm(vm_id(1), &name("web"), node(2));
    let here = vm(vm_id(2), &name("web"), node(1));
    fleet.start_with(1, [misdirected(node(2)), ok(&here)]);
    fleet.start_with(2, [ok(&there), problem(ProblemCode::Forbidden)]);
    let client = fleet.client([1, 2]);
    let get = || client.call(&VM_GET, by_name("web"), no_project(), NoBody);
    assert_eq!(get().await.unwrap().metadata.id, vm_id(1).to_string());
    assert_eq!(get().await.unwrap().metadata.id, vm_id(2).to_string());
}

#[tokio::test]
async fn a_wrong_answer_about_the_place_is_followed_only_once() {
    let fleet = Fleet::default();
    fleet.start(1, |_| misdirected(node(2)));
    fleet.start(2, |_| misdirected(node(1)));
    let client = fleet.client([1, 2]);
    let reply = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
    assert_eq!(code(&reply.unwrap_err()), Some(ProblemCode::Misdirected));
    assert_eq!(fleet.seen().len(), 2);
}

#[tokio::test]
async fn a_node_outside_the_fleet_is_not_dialed() {
    let fleet = Fleet::default();
    fleet.start(1, |seen| match seen.path.as_str() {
        path if path.starts_with("/v1/fleet/roster") => problem(ProblemCode::Forbidden),
        _ => misdirected(node(66)),
    });
    fleet.start(66, |_| ok(&NoBody));
    let client = fleet.client([1]);
    let reply = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
    assert_eq!(code(&reply.unwrap_err()), Some(ProblemCode::Forbidden));
    assert!(fleet.seen().iter().all(|seen| seen.node == node(1)));
}

#[tokio::test]
async fn the_settings_of_a_node_are_asked_from_that_node() {
    let fleet = Fleet::default();
    fleet.start(1, |_| ok(&NoBody));
    fleet.start(2, |_| ok(&NoBody));
    let client = fleet.client([1, 2]);
    let path = roost_api::NodePath {
        node: NodeRef::Id(node(2)),
    };
    let reply = client
        .call(&NODE_SETTINGS_GET, path, NoQuery {}, NoBody)
        .await;
    assert!(matches!(reply, Err(ClientError::Reply(_))));
    assert_eq!(fleet.seen()[0].target(), &RequestTarget::Node(node(2)));
}

#[tokio::test]
async fn a_list_asks_every_node_unless_only_one_is_wanted() {
    let fleet = Fleet::default();
    fleet.start(1, |_| ok(&serde_json::json!({ "items": [] })));
    let client = fleet.client([1]);
    for local in [false, true] {
        let query = ListQuery {
            local,
            ..ListQuery::default()
        };
        client
            .call(&VM_LIST, NoPath {}, query, NoBody)
            .await
            .unwrap();
    }
    let seen = fleet.seen();
    assert_eq!(seen[0].target(), &RequestTarget::Fanout { via: node(1) });
    assert_eq!(seen[1].target(), &RequestTarget::Node(node(1)));
}

fn create(pins: &[(&str, Sha256)]) -> CreateVm {
    let pins: std::collections::BTreeMap<_, _> = pins.iter().copied().collect();
    let create = serde_json::json!({ "name": "web", "spec": {}, "pins": pins });
    serde_json::from_value(create).unwrap()
}

#[tokio::test]
async fn a_new_vm_is_planned_pinned_and_signed_for_the_candidates() {
    let fleet = Fleet::default();
    let id = vm_id(1);
    fleet.start_with(1, [ok(&plan([2, 3])), status(202, &created(id, node(3)))]);
    fleet.start(3, move |_| ok(&vm(id, &name("web"), node(3))));
    let client = fleet.client([1, 3]);
    let mine = Sha256::of(b"mine");
    let body = create(&[("arch", mine)]);
    let made = client
        .call(&VM_CREATE, NoPath {}, NoQuery {}, body)
        .await
        .unwrap();
    assert_eq!(made.vm.status.node.id, node(3));

    let seen = fleet.seen();
    assert_eq!(seen[0].path, "/v1/placement/plan");
    assert_eq!(seen[0].target(), &RequestTarget::Node(node(1)));
    let nodes = vec![node(2), node(3)];
    assert_eq!(
        seen[1].target(),
        &RequestTarget::Place {
            via: node(1),
            nodes
        }
    );
    let sent: CreateVm = serde_json::from_slice(&seen[1].body).unwrap();
    assert!(sent.id.is_some());
    assert_eq!(
        sent.pins,
        [
            (name("arch"), mine),
            (name("debian"), Sha256::of(b"debian"))
        ]
        .into()
    );

    // The reply says where the VM is, so nobody else is asked.
    client
        .call(&VM_GET, by_id(1), no_project(), NoBody)
        .await
        .unwrap();
    assert_eq!(fleet.seen()[2].node, node(3));
}

fn create_on(target: PlacementTarget) -> CreateVm {
    let mut create = create(&[]);
    create.spec.placement.target = target;
    create
}

/// The node that is asked says where the VM can go, and may be wrong or lie.
#[tokio::test]
async fn a_node_that_may_not_have_the_vm_never_gets_it() {
    let auto = || PlacementTarget::Auto;
    let on = |n: u8| PlacementTarget::Node(name(&format!("node-{n}")));
    let pool = || PlacementTarget::Pool(name("vault"));
    for (target, planned, may) in [
        (auto(), vec![2, 3, 1], vec![3, 1]),
        (auto(), vec![2], vec![]),
        (on(2), vec![2], vec![2]),
        (on(3), vec![1, 2, 3], vec![3]),
        (on(3), vec![1], vec![]),
        (pool(), vec![1, 3], vec![3]),
        // Nobody knows whose it is.
        (auto(), vec![9, 3], vec![3]),
        (auto(), vec![9], vec![]),
    ] {
        let case = format!("{target:?} {planned:?}");
        let fleet = Fleet::default();
        fleet.start(1, move |seen| match seen.path.as_str() {
            "/v1/placement/plan" => ok(&plan(planned.clone())),
            "/v1/vms" => status(202, &created(vm_id(1), node(3))),
            _ => problem(ProblemCode::Forbidden),
        });
        let mut context = fleet.context([1]);
        context.members[1].explicit_only = true;
        context.members[2].pools = [name("vault")].into();
        let client = fleet.client_of(context, ConnectOptions::default());
        let made = client.call(&VM_CREATE, NoPath {}, NoQuery {}, create_on(target));
        let made = made.await;
        let allowed: Vec<_> = (fleet.seen().iter())
            .filter_map(|seen| match seen.target() {
                RequestTarget::Place { nodes, .. } => Some(nodes.clone()),
                _ => None,
            })
            .collect();
        if may.is_empty() {
            assert_eq!(code(&made.unwrap_err()), Some(ProblemCode::NoCapacity));
            assert!(allowed.is_empty(), "{case}: {allowed:?}");
        } else {
            made.unwrap();
            let may: Vec<_> = may.into_iter().map(node).collect();
            assert_eq!(allowed, [may], "{case}");
        }
    }
}

#[tokio::test]
async fn a_pin_and_an_id_that_the_caller_chose_are_kept() {
    let fleet = Fleet::default();
    let id = vm_id(1);
    fleet.start_with(1, [ok(&plan([1])), status(202, &created(id, node(1)))]);
    let mine = Sha256::of(b"mine");
    let body = CreateVm {
        id: Some(id),
        ..create(&[("debian", mine)])
    };
    let client = fleet.client([1]);
    client
        .call(&VM_CREATE, NoPath {}, NoQuery {}, body)
        .await
        .unwrap();
    let sent: CreateVm = serde_json::from_slice(&fleet.seen()[1].body).unwrap();
    assert_eq!(
        (sent.id, sent.pins),
        (Some(id), [(name("debian"), mine)].into())
    );
}

#[tokio::test]
async fn a_vm_that_fits_nowhere_is_not_requested() {
    let fleet = Fleet::default();
    fleet.start_with(1, [ok(&plan([]))]);
    let client = fleet.client([1]);
    let reply = client
        .call(&VM_CREATE, NoPath {}, NoQuery {}, create(&[]))
        .await;
    let error = reply.unwrap_err();
    assert_eq!(code(&error), Some(ProblemCode::NoCapacity));
    assert!(
        error.to_string().contains("full: needs 2 GiB more"),
        "{error}"
    );
}

#[tokio::test]
async fn a_channel_that_knows_its_caller_gets_no_proof_and_finds_a_node_itself() {
    let fleet = Fleet::default();
    let id = vm_id(1);
    fleet.start_with(
        1,
        [status(202, &created(id, node(1))), misdirected(node(2))],
    );
    let dialer = std::sync::Arc::new(fleet.transport.clone());
    let client = Client::with_channel(dialer, addr(1), ConnectOptions::default());
    client
        .call(&VM_CREATE, NoPath {}, NoQuery {}, create(&[]))
        .await
        .unwrap();
    let reply = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
    assert_eq!(code(&reply.unwrap_err()), Some(ProblemCode::Misdirected));

    let seen = fleet.seen();
    assert!(
        seen.iter()
            .all(|seen| seen.proof.is_none() && seen.node == node(1))
    );
    assert_eq!(seen[0].path, "/v1/vms");
    let sent: CreateVm = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(sent, create(&[]));
}

#[tokio::test]
async fn a_stale_proof_is_replaced_once() {
    let fleet = Fleet::default();
    let body = vm(vm_id(1), &name("web"), node(1));
    fleet.start_with(1, [problem(ProblemCode::ProofStale), ok(&body)]);
    let client = fleet.client([1]);
    client
        .call(&VM_GET, by_id(1), no_project(), NoBody)
        .await
        .unwrap();
    let seen = fleet.seen();
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0].token, seen[1].token);

    // A real check, against a node that claims to have started later than now.
    let started = roost_types::UnixMillis(now().0 + 60_000);
    fleet.start_since(2, started, |_| panic!("the proof is stale"));
    let client = fleet.client([2]);
    let reply = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
    assert_eq!(code(&reply.unwrap_err()), Some(ProblemCode::ProofStale));
}

#[tokio::test]
async fn a_lost_answer_is_unknown_for_a_change_and_harmless_for_a_read() {
    for answer in [|| Answer::HangUp, || Answer::Silence] {
        let fleet = Fleet::default();
        fleet.start(1, move |_| answer());
        let options = ConnectOptions {
            timeout: Some(Duration::from_millis(200)),
            ..ConnectOptions::default()
        };
        let client = fleet.client_with([1], options);
        let read = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
        assert!(matches!(
            read,
            Err(ClientError::Lost(_) | ClientError::Timeout)
        ));
        let query = DeleteVmQuery::default();
        let change = client.call(&VM_DELETE, by_id(1), query, NoBody).await;
        assert!(matches!(change, Err(ClientError::UnknownOutcome)));
        assert_eq!(fleet.seen().len(), 2);
    }
}

#[tokio::test]
async fn a_lost_answer_about_a_new_vm_names_the_vm() {
    let fleet = Fleet::default();
    let plan = plan([1]);
    fleet.start_with(1, [ok(&plan), Answer::HangUp, ok(&plan), Answer::HangUp]);
    let client = fleet.client([1]);
    let reply = client.call(&VM_CREATE, NoPath {}, NoQuery {}, create(&[]));
    let Err(ClientError::MaybeCreated { vm, via }) = reply.await else {
        panic!("the outcome is unknown");
    };
    let (made_up, asked) = (vm, Some(node(1)));
    assert_eq!(via, asked);
    // With the id, the node says first where the VM is, if it is there.
    let mut again = create(&[]);
    again.id = Some(made_up);
    let reply = client.call(&VM_CREATE, NoPath {}, NoQuery {}, again).await;
    let Err(ClientError::MaybeCreated { vm, via }) = reply else {
        panic!("the outcome is unknown");
    };
    assert_eq!((vm, via), (made_up, asked));
    let asked: Vec<_> = (fleet.seen().iter())
        .map(|seen| serde_json::from_slice::<serde_json::Value>(&seen.body).unwrap()["id"].clone())
        .collect();
    let id = serde_json::json!(made_up);
    assert_eq!(asked, [serde_json::Value::Null, id.clone(), id.clone(), id]);
}

struct TakesTime(MemoryTransport, Duration);

#[async_trait]
impl Dialer for TakesTime {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        tokio::time::sleep(self.1).await;
        self.0.dial(to).await
    }
}

#[tokio::test]
async fn a_limit_for_the_answer_does_not_count_the_way_to_the_node() {
    let (way, limit) = (Duration::from_millis(400), Duration::from_millis(200));
    let fleet = Fleet::default();
    fleet.start_with(
        1,
        [
            ok(&vm(vm_id(1), &name("web"), node(1))),
            Answer::Silence,
            Answer::Silence,
        ],
    );
    let dialer = TakesTime(fleet.transport.clone(), way);
    let signer = RequestSigner::device(fleet.id, fleet.device.clone());
    let options = ConnectOptions::default();
    let client = Client::with_dialer(Arc::new(dialer), signer, fleet.context([1]), options);
    let client = client.answered_within(limit);
    let get = || client.call(&VM_GET, by_id(1), no_project(), NoBody);
    get().await.unwrap();
    assert!(matches!(get().await, Err(ClientError::Timeout)));
    let query = DeleteVmQuery::default();
    let change = client.call(&VM_DELETE, by_id(1), query, NoBody).await;
    assert!(matches!(change, Err(ClientError::UnknownOutcome)));
}

/// Reaches node 1 only so many times.
struct LosesFirst {
    transport: MemoryTransport,
    left: AtomicUsize,
}

#[async_trait]
impl Dialer for LosesFirst {
    async fn dial(&self, to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        if to.node == node(1) {
            let one_less = |left: usize| left.checked_sub(1);
            let counted = (self.left).try_update(Ordering::Relaxed, Ordering::Relaxed, one_less);
            counted.map_err(|_| DialError::Timeout)?;
        }
        self.transport.dial(to).await
    }
}

#[tokio::test]
async fn a_new_vm_goes_through_another_node_if_the_first_dies_after_the_plan() {
    let fleet = Fleet::default();
    fleet.start_with(1, [ok(&plan([1, 2]))]);
    fleet.start_with(
        2,
        [ok(&plan([2])), status(202, &created(vm_id(1), node(2)))],
    );
    let dialer = LosesFirst {
        transport: fleet.transport.clone(),
        // Once to see that it is there, and once for the plan.
        left: 2.into(),
    };
    let signer = RequestSigner::device(fleet.id, fleet.device.clone());
    let options = ConnectOptions::default();
    let client = Client::with_dialer(Arc::new(dialer), signer, fleet.context([1, 2]), options);
    let made = client.call(&VM_CREATE, NoPath {}, NoQuery {}, create(&[]));
    assert_eq!(made.await.unwrap().vm.status.node.id, node(2));
    // Nobody has seen the id, so the second plan is not a question about the first node.
    let ids: Vec<_> = (fleet.seen().iter())
        .map(|seen| serde_json::from_slice::<serde_json::Value>(&seen.body).unwrap()["id"].clone())
        .collect();
    let [first, second, made] = &ids[..] else {
        panic!("{ids:?}");
    };
    assert!(
        first.is_null() && second.is_null() && made.is_string(),
        "{ids:?}"
    );
}

#[tokio::test]
async fn a_plan_without_an_answer_changed_nothing() {
    let fleet = Fleet::default();
    fleet.start(1, |_| Answer::HangUp);
    let client = fleet.client([1]);
    let reply = client.call(&VM_CREATE, NoPath {}, NoQuery {}, create(&[]));
    assert!(matches!(reply.await, Err(ClientError::Lost(_))));
}

#[tokio::test]
async fn a_reply_without_a_body_is_a_success() {
    let fleet = Fleet::default();
    fleet.start(1, |_| Answer::Raw(204, ""));
    let client = fleet.client([1]);
    let path = roost_api::ImagePath {
        image: name("debian"),
    };
    let query = roost_api::DeleteQuery::default();
    client
        .call(&IMAGE_DELETE, path, query, NoBody)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_unreachable_node_is_not_an_unknown_outcome() {
    let fleet = Fleet::default();
    let client = fleet.client([1]);
    let change = client.call(&VM_DELETE, by_id(1), DeleteVmQuery::default(), NoBody);
    assert!(matches!(change.await, Err(ClientError::Dial(_))));
}

#[tokio::test]
async fn a_reply_that_is_not_a_problem_is_reported_with_its_status() {
    let fleet = Fleet::default();
    fleet.start(1, |_| Answer::Raw(502, "<html>"));
    let client = fleet.client([1]);
    let reply = client.call(&VM_GET, by_id(1), no_project(), NoBody).await;
    let error = reply.unwrap_err().to_string();
    assert!(error.contains("502"), "{error}");
}

#[tokio::test]
async fn a_request_signed_for_one_node_is_refused_by_another() {
    let fleet = Fleet::default();
    fleet.start(1, |_| ok(&NoBody));
    fleet.start(2, |_| panic!("the proof names another node"));
    let client = fleet.client([1]);
    client
        .call(&WHOAMI_GET, NoPath {}, NoQuery {}, NoBody)
        .await
        .unwrap_err();
    let seen = fleet.seen().remove(0);

    let connection = fleet.transport.dial(&addr(2)).await.unwrap();
    let request = http::Request::get(&seen.path)
        .header("host", "roost")
        .header(roost_api::PROOF_HEADER, seen.token.unwrap())
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let io = connection.open().await.unwrap();
    let reply = roost_transport::send(io, request).await.unwrap();
    assert_eq!(reply.status(), 401);
}
