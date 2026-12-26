//! Finding VMs, and waiting for what was started.

use std::time::Duration;

use berth_api::{DeleteVmQuery, NoBody, OpState, ProblemCode, ops::VM_DELETE};
use berth_auth::Signed;
use berth_client::ClientError;
use berth_fleet_core::VmRecord;
use berth_types::{FleetId, Name, VmRef};

use crate::{
    fleet::{Answer, Fleet, misdirected, name, node, node_key, ok, problem, status},
    objects::{by_name, code, operation, record, record_in, vm_id},
};

async fn locate(answer: Answer, vm: &VmRef) -> Result<VmRecord, ClientError> {
    let fleet = Fleet::default();
    fleet.start_with(1, [answer]);
    let client = fleet.client([1]);
    let signed = client.locate(vm, &Name::default_project()).await?;
    Ok(signed.peek_unverified().unwrap())
}

#[tokio::test]
async fn a_vm_is_located_by_the_signature_of_its_node() {
    let web = VmRef::Name(name("web"));
    let good = || ok(&record(vm_id(1), node(2), 2));
    assert_eq!(locate(good(), &web).await.unwrap().node, node(2));
    assert_eq!(
        locate(good(), &VmRef::Id(vm_id(1))).await.unwrap().vm,
        vm_id(1)
    );

    let mut inconsistent = record(vm_id(1), node(3), 3).peek_unverified().unwrap();
    inconsistent.node = node(2);
    let signed = Signed::sign(&inconsistent, &node_key(2)).unwrap();
    let missing = locate(ok(&signed), &web).await;
    assert!(matches!(missing, Err(ClientError::Reply(_))));

    let forged = locate(ok(&record(vm_id(1), node(2), 3)), &web).await;
    assert!(matches!(forged, Err(ClientError::Reply(_))));
    let old = record_in(FleetId::new([1; 16]), vm_id(1), node(2), 2);
    let of_an_old_fleet = locate(ok(&old), &web).await;
    assert!(matches!(of_an_old_fleet, Err(ClientError::Reply(_))));
    for other in [VmRef::Id(vm_id(2)), VmRef::Name(name("db"))] {
        assert!(matches!(
            locate(good(), &other).await,
            Err(ClientError::Reply(_))
        ));
    }
    let twice = locate(problem(ProblemCode::ClaimedTwice), &web).await;
    assert_eq!(code(&twice.unwrap_err()), Some(ProblemCode::ClaimedTwice));
}

#[tokio::test]
async fn a_second_node_that_claims_a_known_vm_is_not_believed() {
    let fleet = Fleet::default();
    let claims = |n| ok(&record(vm_id(1), node(n), n));
    fleet.start_with(1, [claims(2), claims(3)]);
    let client = fleet.client([1]);
    let (vm, project) = (VmRef::Id(vm_id(1)), Name::default_project());
    client.locate(&vm, &project).await.unwrap();
    let error = client.locate(&vm, &project).await.unwrap_err();
    assert_eq!(code(&error), Some(ProblemCode::ClaimedTwice));
}

#[tokio::test]
async fn waiting_asks_the_host_until_the_operation_has_finished() {
    let fleet = Fleet::default();
    let step = |state| operation(1, vm_id(1), node(2), state);
    fleet.start_with(1, [misdirected(node(2))]);
    fleet.start_with(
        2,
        [
            status(202, &step(OpState::Running)),
            ok(&step(OpState::Running)),
            // The daemon restarts while the guest shuts down.
            Answer::HangUp,
            problem(ProblemCode::Unavailable),
            problem(ProblemCode::ProofStale),
            problem(ProblemCode::ProofStale),
            ok(&step(OpState::Failed)),
        ],
    );
    let client = fleet.client([1, 2]);
    let query = DeleteVmQuery::default();
    let started = client.call(&VM_DELETE, by_name("web"), query, NoBody).await;
    let started = started.unwrap();
    let limit = Duration::from_secs(20);
    let mut states = Vec::new();
    let finished = client.wait_with(&started, limit, |operation| {
        states.push(operation.unwrap().state);
    });
    assert_eq!(finished.await.unwrap().state, OpState::Failed);
    let running = OpState::Running;
    assert_eq!(states, [running, running, OpState::Failed]);
    let trace = fleet.trace();
    assert_eq!(trace.len(), 8);
    assert!(
        trace[2..]
            .iter()
            .all(|(node_id, path)| { *node_id == node(2) && path.starts_with("/v1/operations/") })
    );
}

#[tokio::test(start_paused = true)]
async fn whoever_waits_hears_that_the_node_is_silent() {
    let fleet = Fleet::default();
    let running = operation(1, vm_id(1), node(2), OpState::Running);
    let done = operation(1, vm_id(1), node(2), OpState::Succeeded);
    let answers = (0..6).map(|_| Answer::HangUp).chain([ok(&done)]);
    fleet.start_with(2, answers.collect::<Vec<_>>());
    let client = fleet.client([1, 2]);
    let mut silent = 0;
    let finished = client.wait_with(&running, Duration::from_secs(60), |state| {
        silent += u32::from(state.is_err());
    });
    assert_eq!(finished.await.unwrap().state, OpState::Succeeded);
    assert_eq!(silent, 2);
}

#[tokio::test]
async fn waiting_ends_in_time_and_starts_at_the_node_of_the_operation() {
    let fleet = Fleet::default();
    let running = operation(1, vm_id(1), node(2), OpState::Running);
    let reply = running.clone();
    fleet.start(1, |_| panic!("the operation says where it runs"));
    fleet.start(2, move |_| ok(&reply));
    let client = fleet.client([1, 2]);
    let waited = client.wait(&running, Duration::from_millis(120)).await;
    assert!(matches!(waited, Err(ClientError::Timeout)));
    assert!(!fleet.seen().is_empty());
}
