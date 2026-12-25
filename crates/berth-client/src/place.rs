use std::collections::BTreeMap;

use berth_api::{
    CreateVm, NoPath, NoQuery, OpScope, Operation, PlanReply, PlanRequest, Problem, VmCreated,
    ops::{OPERATION_GET, PLACEMENT_PLAN, VM_CREATE},
};
use berth_auth::Signed;
use berth_fleet_core::VmRecord;
use berth_types::{Name, NodeId, Sha256, VmId, VmRef};
use serde::de::DeserializeOwned;

use crate::{
    ClientError,
    clock::now,
    draft::{Content, Draft, Hosted},
    route::Learned,
};

/// The body of the operation that places a VM.
pub(crate) struct Placed(CreateVm);

impl Placed {
    pub(crate) fn of(draft: &Draft) -> Result<Self, ClientError> {
        let Content::Json(json) = &draft.content else {
            return Err(ClientError::Reply("placement needs a document".into()));
        };
        let id = draft.spec.id;
        if id != VM_CREATE.spec.id {
            return Err(Problem::not_implemented(&format!("placement for {id}")).into());
        }
        parse(json).map(Self)
    }

    pub(crate) fn plan(&self) -> Result<Draft, ClientError> {
        let content = Content::json(&PlanRequest {
            project: self.0.project.clone(),
            spec: self.0.spec.clone(),
        })?;
        Draft::new(&PLACEMENT_PLAN, &NoPath {}, &NoQuery {}, content)
    }

    /// Fixes which image each name means. With `mint` it also fixes the VM's id, so that the
    /// request can be repeated without making a second VM.
    pub(crate) fn pinned(
        self,
        images: BTreeMap<Name, Sha256>,
        mint: bool,
    ) -> Result<Content, ClientError> {
        let Self(mut create) = self;
        if mint {
            (create.id).get_or_insert_with(|| VmId::new(now(), rand::random()));
        }
        for (name, digest) in images {
            create.pins.entry(name).or_insert(digest);
        }
        Content::json(&create)
    }
}

fn parse<T: DeserializeOwned>(json: &[u8]) -> Result<T, ClientError> {
    serde_json::from_slice(json).map_err(|error| ClientError::Reply(error.to_string()))
}

/// The nodes that may take the VM, best first.
pub(crate) fn candidates(plan: &PlanReply) -> Result<Vec<NodeId>, ClientError> {
    let chosen = &plan.decision.chosen;
    if chosen.is_empty() {
        return Err(Problem::no_candidate(&plan.decision).into());
    }
    Ok(chosen.iter().map(|node| node.node).collect())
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
