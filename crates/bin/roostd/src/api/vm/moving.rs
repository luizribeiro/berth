//! A source can retry a copy up to surrender. From then on it may only retry the
//! same signed decision, even if the caller disconnects or either node restarts.

mod auth;
mod wire;

use super::super::{
    Reply,
    call::Call,
    routes::{Routes, invalid},
};
use auth::{Evidence, authorize_move, evidence, move_vm};
use roost_api::{MoveReply, MoveVm, NoPath, NoQuery, Problem, ProblemCode, ops};
use roost_auth::{Permit, Principal, Signed};
use roost_fleet_core::{HandOver, Roster, VmRecord};
use roost_service::{
    About, Deps, failpoint,
    moving::{
        self, Cancellation, Move, Phase, Ready,
        depart::{self, Departure, Source},
    },
};
use roost_transport::ApiStream;
use roost_types::{Blake3, NodeId, OperationId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, broadcast};
use wire::Wire;

#[derive(Serialize, Deserialize)]
enum Request {
    Offer(Box<Offer>),
    Activate {
        operation: OperationId,
        step: Signed<HandOver>,
    },
    Discard {
        plan: Box<Move>,
        cancelled: Signed<Cancellation>,
    },
}

#[derive(Serialize, Deserialize)]
struct Offer {
    plan: Move,
    definition: Value,
    evidence: Evidence,
}

fn content(definition: &Value, disks: Blake3) -> Blake3 {
    let mut data = definition.to_string().into_bytes();
    data.extend_from_slice(disks.as_bytes());
    Blake3::of(&data)
}

fn busy() -> Problem {
    Problem::new(
        ProblemCode::Locked,
        "a move is already transferring data on this node",
    )
}

fn conflict(why: &str) -> Problem {
    Problem::new(ProblemCode::Conflict, why)
}

async fn connect(deps: &Deps, to: NodeId) -> Result<Wire, Problem> {
    let io = deps.late.fleet()?.move_stream(to).await?;
    Ok(Wire::new(ApiStream::client(io).await))
}

pub(super) fn add(routes: &mut Routes) {
    routes.add(&ops::VM_MOVE, move_vm);
    routes.add_raw(&ops::NODERPC_MOVE, accept);
}

async fn accept(call: Call, _: NoPath, _: NoQuery) -> Result<Reply, Problem> {
    let nodes = call.deps().late.fleet()?.node_facts();
    let target = roost_auth::Target::node(call.me(), &nodes);
    call.permit(&target)
        .await?
        .require(ops::NODERPC_MOVE.spec.id)?;
    let Principal::Node { node: from } = *call.principal()? else {
        return Err(invalid("the source must be a node"));
    };
    let (reply, io) = call.accept_stream()?;
    tokio::spawn(async move {
        let Ok(io) = io.await else { return };
        let mut wire = Wire::new(ApiStream::server(io).await);
        if let Err(problem) = respond(&call, from, &mut wire).await {
            let _ = wire.write(&Err::<(), _>(problem)).await;
        }
        let _ = wire.0.close().await;
    });
    Ok(reply)
}

async fn respond(call: &Call, from: NodeId, wire: &mut Wire) -> Result<(), Problem> {
    let request = wire.read::<Request>().await?;
    let vms = call.deps().late.vms()?;
    let target = vms.destination()?;
    let _guard = call.api.moves.incoming.try_lock().map_err(|_| busy())?;
    let reply = match request {
        Request::Offer(offer) => return receive(call, from, wire, *offer).await,
        Request::Activate { operation, step } => {
            let saved = call
                .deps()
                .store
                .read(move |tx| moving::lookup(tx, operation))
                .await?;
            let Some((plan, _)) = saved else {
                return Err(conflict("unknown move"));
            };
            if plan.from != from || plan.to != call.me() {
                return Err(conflict("this move belongs to another node"));
            }
            let receipt = target.activate(operation, step).await?;
            failpoint!("move.after_activate");
            Some(receipt)
        }
        Request::Discard { plan, cancelled } => {
            if plan.from != from || plan.to != call.me() {
                return Err(conflict("this move belongs to another node"));
            }
            target.discard(*plan, cancelled).await?;
            None
        }
    };
    wire.write(&Ok::<_, Problem>(reply)).await
}

fn changed() -> Problem {
    conflict("fleet membership or permissions changed during transfer")
}

// A cut connection leaves the source fenced. Both sides can safely stop moving
// bytes while a new request must prove the complete set of permissions again.
async fn permission_ends(call: &Call, approved: &Roster) -> Problem {
    let Ok(fleet) = call.deps().late.fleet() else {
        return changed();
    };
    let mut changes = fleet.roster_changes();
    tokio::select! {
        _ = changes.wait_for(|roster| roster.head() != approved.head()) => {}
        () = call.caller_is_gone() => {}
    }
    changed()
}

async fn receive(call: &Call, from: NodeId, wire: &mut Wire, offer: Offer) -> Result<(), Problem> {
    let Offer {
        plan,
        definition,
        evidence,
    } = offer;
    let operation = plan.operation;
    let deps = call.deps();
    let vms = deps.late.vms()?;
    let target = vms.destination()?;
    let record = call.record(&plan.source)?;
    if plan.from != from || plan.to != call.me() || record.vm != plan.vm || record.node != from {
        return Err(conflict("the VM record does not match the move"));
    }
    let approved = call.roster()?;
    let head = approved.head();
    let spec = target.spec(&definition)?;
    let request = authorize_move(call, &evidence, &plan.source, &spec).await?;
    if request.switch_backend != plan.switch_backend {
        return Err(invalid(
            "the backend transition differs from the signed move request",
        ));
    }
    if request.cancel {
        return Err(invalid("a cancellation cannot reserve a destination"));
    }
    let existing = deps
        .store
        .read(move |tx| moving::lookup(tx, operation))
        .await?;
    let blockers = if let Some((saved, phase)) = existing {
        if saved != plan || !matches!(phase, Phase::Reserved(_) | Phase::Verified(_)) {
            return Err(conflict("the move has already ended or changed"));
        }
        Vec::new()
    } else {
        let mut blockers: Vec<_> = target
            .check(plan.clone(), definition.clone())
            .await?
            .into_iter()
            .map(|p| p.detail)
            .collect();
        let roster = call.roster()?;
        let node = deps.node.clone();
        let checked = deps
            .store
            .read(move |tx| {
                moving::Moves {
                    node: &node,
                    roster: &roster,
                }
                .check_return(tx, record.vm, &record)
            })
            .await;
        if let Err(error) = checked {
            blockers.push(Problem::from(error).detail);
        }
        blockers
    };
    wire.write(&Ok::<_, Problem>(&blockers)).await?;
    if request.dry_run || !blockers.is_empty() || !wire.read::<bool>().await? {
        return Ok(());
    }
    if call.roster()?.head() != head {
        return Err(conflict(
            "fleet membership or permissions changed, retry the move",
        ));
    }
    let stage = target.reserve(plan, definition.clone()).await?;
    failpoint!("move.after_reserve");
    wire.write(&Ok::<_, Problem>(&stage.ready)).await?;
    if stage.ready.is_some() {
        return Ok(());
    }
    wire.begin_copy();
    let disks = tokio::select! {
        biased;
        problem = permission_ends(call, &approved) => return Err(problem),
        disks = wire.import(deps, &stage.volumes) => disks?,
    };
    let digest = content(&definition, disks);
    if wire.read::<Blake3>().await? != digest {
        return Err(conflict("the copied VM does not match the source"));
    }
    if call.roster()?.head() != head {
        return Err(changed());
    }
    let ready = target.verified(operation, digest).await?;
    failpoint!("move.after_verified");
    wire.write(&Ok::<_, Problem>(ready)).await
}

async fn run(
    call: &Call,
    permit: &Permit,
    to: NodeId,
    request: MoveVm,
    seen: &str,
    approved: &Roster,
) -> Result<MoveReply, Problem> {
    let vm = permit.vm_id()?;
    let deps = call.deps();
    let vms = deps.late.vms()?;
    let source = vms.source()?;
    let from = call.me();
    let mut reply = MoveReply {
        unavailable: false,
        vm,
        from,
        to,
        blockers: Vec::new(),
        complete: false,
    };
    if from == to {
        let current = deps.store.read(move |tx| moving::current(tx, vm)).await?;
        if !request.cancel
            && !request.dry_run
            && let Some((plan, Phase::Active { .. })) = current
            && plan.switch_backend == request.switch_backend
        {
            reply.complete = true;
            reply.from = plan.from;
            return Ok(reply);
        }
        if request.dry_run {
            reply.blockers.push("the VM is already on that node".into());
            return Ok(reply);
        }
        return Err(conflict("the VM is already on that node"));
    }
    let transfers = &call.api.moves;
    if request.cancel {
        let current = deps.store.read(move |tx| moving::current(tx, vm)).await?;
        let Some((pending, Phase::Intent | Phase::Blocked)) = current else {
            return Err(conflict("there is no move left to cancel"));
        };
        if pending.to != to {
            return Err(conflict("another node is the destination of this move"));
        }
        // The copy may still be reading the disks. Its host block must stay up
        // until the writer of the decision has stopped driving that operation.
        let _ = transfers.stop.send(pending.operation);
        let _guard = tokio::time::timeout(Duration::from_secs(15), transfers.outgoing.lock())
            .await
            .map_err(|_| busy())?;
        let plan = source.cancel(vm, pending.operation).await?;
        source.release(vm, plan.operation).await?;
        if let Err(error) = deliver(deps, source, plan.operation).await {
            tracing::warn!(%vm, %error, "retrying destination cleanup after cancellation");
        }
        return Ok(reply);
    }

    let _guard = transfers.outgoing.try_lock().map_err(|_| busy())?;
    let mut cancellations = transfers.stop.subscribe();
    let head = approved.head();
    let outgoing = source
        .inspect(permit, to, seen, request.switch_backend.clone())
        .await?;
    let plan = outgoing.plan;
    if plan.switch_backend != request.switch_backend {
        return Err(conflict(
            "retry with the same backend transition as the pending move",
        ));
    }
    let operation = plan.operation;
    reply.blockers = outgoing.blockers;
    let Some(definition) = outgoing.definition else {
        if request.dry_run {
            return Ok(reply);
        }
        return Err(conflict(&reply.blockers.join("; ")));
    };
    let offer = Offer {
        plan: plan.clone(),
        definition: definition.clone(),
        evidence: evidence(call, to)?,
    };
    if call.roster()?.head() != head {
        return Err(changed());
    }
    let mut wire = match connect(deps, to).await {
        Ok(wire) => wire,
        Err(problem) if request.dry_run => {
            reply.unavailable = true;
            reply.blockers.push(problem.detail);
            return Ok(reply);
        }
        Err(problem) => return Err(problem),
    };
    wire.write(&Request::Offer(Box::new(offer))).await?;
    let remote: Vec<String> = wire.answer().await?;
    for reason in remote {
        if !reply.blockers.contains(&reason) {
            reply.blockers.push(reason);
        }
    }
    if request.dry_run {
        return Ok(reply);
    }
    if !reply.blockers.is_empty() {
        let _ = wire.write(&false).await;
        return Err(conflict(&reply.blockers.join("; ")));
    }
    if call.roster()?.head() != head {
        return Err(conflict(
            "fleet membership or permissions changed, retry the move",
        ));
    }
    source.block(plan.clone(), seen).await?;
    let copy = async {
        failpoint!("move.after_block");
        if call.roster()?.head() != head || !call.is_live().await {
            return Err(changed());
        }
        wire.write(&true).await?;
        let ready = match wire.answer::<Option<Signed<Ready>>>().await? {
            Some(ready) => ready,
            None => {
                wire.begin_copy();
                let disks = wire.export(deps, &outgoing.volumes).await?;
                let digest = content(&definition, disks);
                source.copied(operation, digest).await?;
                wire.write(&digest).await?;
                wire.answer().await?
            }
        };
        Ok::<_, Problem>(ready)
    };
    let cancelled = async {
        loop {
            match cancellations.recv().await {
                Ok(id) if id == operation => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    let ready = tokio::select! {
        biased;
        () = cancelled => return Err(conflict("cancellation requested during the move")),
        problem = permission_ends(call, approved) => return Err(problem),
        receipt = copy => receipt?,
    };
    if call.roster()?.head() != head || !call.is_live().await {
        return Err(changed());
    }
    source.surrender(plan, ready).await?;
    failpoint!("move.after_surrender");
    deliver(deps, source, operation).await.map_err(|error| {
        Problem::new(
            ProblemCode::OutcomeUnknown,
            format!(
                "the source surrendered the VM and will keep retrying delivery: {}",
                error.detail
            ),
        )
    })?;
    reply.complete = true;
    Ok(reply)
}

async fn deliver(deps: &Deps, source: &dyn Source, operation: OperationId) -> Result<(), Problem> {
    let saved = deps
        .store
        .read(move |tx| moving::lookup(tx, operation))
        .await?;
    let Some((plan, phase)) = saved else {
        return Err(conflict("unknown move"));
    };
    let to = plan.to;
    let request = match phase {
        Phase::Surrendered {
            step,
            confirmed: None,
            ..
        } => {
            source.retire(plan).await?;
            Request::Activate { operation, step }
        }
        Phase::Cancelled(cancelled) => {
            // Only a member can receive the discard. Keep it pending in case the node rejoins.
            if deps.late.fleet()?.roster().node(&to).is_none() {
                return Ok(());
            }
            Request::Discard {
                plan: Box::new(plan),
                cancelled,
            }
        }
        Phase::Surrendered {
            confirmed: Some(_), ..
        } => return source.expire(operation).await,
        _ => return Ok(()),
    };
    let mut wire = connect(deps, to).await?;
    wire.write(&request).await?;
    let receipt = wire.answer::<Option<Signed<VmRecord>>>().await?;
    source.delivered(operation, receipt).await
}

// A dropped connection must release the stream slot before another writer can use
// the staging volumes. Each direction is independent so opposite moves can cross.
pub struct Transfers {
    stop: broadcast::Sender<OperationId>,
    incoming: Mutex<()>,
    outgoing: Arc<Mutex<()>>,
}

impl Transfers {
    pub fn new(deps: &Deps) -> Self {
        let transfers = Self {
            incoming: Mutex::default(),
            outgoing: Arc::default(),
            stop: broadcast::channel(16).0,
        };
        let guard = Arc::downgrade(&transfers.outgoing);
        let deps = deps.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = deps.late.left() => break,
                    () = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
                let Some(guard) = guard.upgrade() else { break };
                let Ok(_lock) = guard.try_lock() else {
                    continue;
                };
                if let Err(error) = replay(&deps).await {
                    tracing::warn!(%error, "cannot replay VM moves");
                }
            }
        });
        transfers
    }
}

async fn replay(deps: &Deps) -> Result<(), Problem> {
    let (releases, departures) = deps
        .store
        .read(|tx| Ok((depart::releases(tx)?, tx.list::<Departure>()?)))
        .await?;
    if releases.is_empty() && departures.is_empty() {
        return Ok(());
    }
    let vms = deps.late.vms()?;
    let source = vms.source()?;
    for (vm, operation) in releases {
        if let Err(error) = source.release(vm, operation).await {
            tracing::warn!(%vm, %error, "cannot release the host move block");
        }
    }
    for saved in departures {
        let operation = saved.record.operation;
        if let Err(error) = deliver(deps, source, operation).await {
            tracing::warn!(%operation, %error, "cannot complete the VM move");
        }
    }
    Ok(())
}
