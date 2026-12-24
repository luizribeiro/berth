use std::collections::BTreeMap;

use berth_api::{
    CreateVm, NoPath, NoQuery, OpScope, Operation, PlanReply, PlanRequest, Problem, ProblemCode,
    RunSandbox, VmCreated,
    ops::{OPERATION_GET, PLACEMENT_PLAN, SANDBOX_RUN, VM_CREATE},
    sandbox_to_create,
};
use berth_auth::Signed;
use berth_fleet_core::{Decision, VmRecord};
use berth_types::{Name, NodeId, Sha256, VmId, VmRef};
use serde::de::DeserializeOwned;

use crate::{
    ClientError,
    clock::now,
    draft::{Content, Draft, Hosted},
    route::Learned,
};

/// The body of an operation that places a VM.
pub(crate) enum Placed {
    Vm(CreateVm),
    Sandbox(RunSandbox),
}

impl Placed {
    pub(crate) fn of(draft: &Draft) -> Result<Self, ClientError> {
        let Content::Json(json) = &draft.content else {
            return Err(ClientError::Reply("placement needs a document".into()));
        };
        let id = draft.spec.id;
        if id == VM_CREATE.spec.id {
            parse(json).map(Self::Vm)
        } else if id == SANDBOX_RUN.spec.id {
            parse(json).map(Self::Sandbox)
        } else {
            Err(Problem::not_implemented(&format!("placement for {id}")).into())
        }
    }

    pub(crate) fn plan(&self) -> Result<Draft, ClientError> {
        let CreateVm { project, spec, .. } = match self {
            Self::Vm(create) => create.clone(),
            Self::Sandbox(run) => sandbox_to_create(run),
        };
        let content = Content::json(&PlanRequest { project, spec })?;
        Draft::new(&PLACEMENT_PLAN, &NoPath {}, &NoQuery {}, content)
    }

    /// Fixes which image each name means. With `mint` it also fixes the VM's id, so that the
    /// request can be repeated without making a second VM.
    pub(crate) fn pinned(
        mut self,
        images: BTreeMap<Name, Sha256>,
        mint: bool,
    ) -> Result<Content, ClientError> {
        let (id, pins) = match &mut self {
            Self::Vm(create) => (&mut create.id, &mut create.pins),
            Self::Sandbox(run) => (&mut run.id, &mut run.pins),
        };
        if mint {
            id.get_or_insert_with(|| VmId::new(now(), rand::random()));
        }
        for (name, digest) in images {
            pins.entry(name).or_insert(digest);
        }
        match &self {
            Self::Vm(create) => Content::json(create),
            Self::Sandbox(run) => Content::json(run),
        }
    }
}

fn parse<T: DeserializeOwned>(json: &[u8]) -> Result<T, ClientError> {
    serde_json::from_slice(json).map_err(|error| ClientError::Reply(error.to_string()))
}

/// The nodes that may take the VM, best first.
pub(crate) fn candidates(plan: &PlanReply) -> Result<Vec<NodeId>, ClientError> {
    let Decision { chosen, rejected } = &plan.decision;
    if !chosen.is_empty() {
        return Ok(chosen.iter().map(|node| node.node).collect());
    }
    let reasons: Vec<_> = rejected
        .iter()
        .map(|node| format!("{}: {}", node.name, node.reasons.join(", ")))
        .collect();
    Err(Problem::new(ProblemCode::NoCapacity, reasons.join("; ")).into())
}

/// Checks that the node named in the record signed it. Ids are digests of keys, so this needs no
/// roster.
pub fn verify_record(signed: &Signed<VmRecord>) -> Result<VmRecord, ClientError> {
    let key = signed.claimed_key();
    let record = signed
        .verify(key)
        .map_err(|error| ClientError::Reply(format!("the record of the VM: {error}")))?
        .into_inner();
    if NodeId::from_digest(&key.digest()) != record.node {
        return Err(ClientError::Reply(
            "the record of the VM is not signed by its node".into(),
        ));
    }
    Ok(record)
}

/// Remembers which node answered, so the next request for the same thing goes there at once.
pub(crate) fn learn(learned: &mut Learned, draft: &Draft, node: NodeId, reply: &[u8]) {
    let scope = draft.spec.scope;
    if scope == OpScope::Home {
        learned.home = Some(node);
    }
    if let Some(hosted) = draft.hosted.as_ref().filter(|_| scope == OpScope::Host) {
        learned.remember(hosted.clone(), node);
    }
    if draft.spec.success != 202 && draft.spec.id != OPERATION_GET.spec.id {
        return;
    }
    let operation = parse::<VmCreated>(reply)
        .map(|created| created.operation)
        .or_else(|_| parse::<Operation>(reply));
    let Ok(operation) = operation else {
        return;
    };
    learned.remember(Hosted::Operation(operation.id), operation.node);
    if let Some(vm) = operation.vm {
        learned.remember(Hosted::Vm(VmRef::Id(vm), None), operation.node);
    }
}
