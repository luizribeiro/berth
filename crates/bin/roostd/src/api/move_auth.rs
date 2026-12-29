//! Each node checks the caller against its own roster before agreeing to a move.

use std::{
    collections::BTreeSet,
    sync::{Arc, PoisonError},
};

use http::Request;
use roost_api::{MoveReply, MoveVm, Problem, ProblemCode, ProjectQuery, VmPath, ops};
use roost_auth::{
    BodyDigest, COVERED_HEADERS, Denied, DenyCode, MAX_PROOF_LIFETIME, NodeRef, ObservedBody,
    Permit, Principal, Privilege, RequestProof, RequestTarget, RequestView, Signed, SignerId,
    Target, VerifyContext, VerifyError, headers_digest, verify_request,
};
use roost_fleet_core::VmRecord;
use roost_service::settings;
use roost_spec::CompleteSpec;
use roost_types::{Blake3, Name, NodeId, Reach, UnixMillis, VmRef};
use serde::{Deserialize, Serialize};

use super::{
    Caller, Spender,
    call::{Also, Call},
    resolve::target_of,
    routes::{invalid, parse},
    vm::internal,
};

fn destination(call: &Call, request: &MoveVm) -> Result<NodeId, Problem> {
    // The source can still undo a reservation after the destination leaves the roster.
    if request.cancel
        && let NodeRef::Id(id) = &request.to
    {
        return Ok(*id);
    }
    let roster = call.roster()?;
    let node = roster.nodes().find(|node| match &request.to {
        NodeRef::Id(id) => node.id == *id,
        NodeRef::Name(name) => node.name == *name,
    });
    node.map(|node| node.id)
        .ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such node"))
}

async fn permit(
    call: &Call,
    source: &Target,
    to: NodeId,
    spec: &CompleteSpec,
    request: &MoveVm,
) -> Result<Permit, Problem> {
    if !matches!(
        call.principal()?,
        Principal::User { .. }
            | Principal::Token { .. }
            | Principal::LocalAdmin { manifest: None, .. }
    ) {
        let denied = Denied::new(DenyCode::NoRole, "only a person or a token can move a VM");
        return Err(call.deny(source, denied).await?);
    }
    if request.cancel {
        return call
            .permit_by_hand(
                call.spec,
                source,
                Also::uses(&[(Privilege::VmPower, source.clone())]),
            )
            .await;
    }
    let project = source
        .project
        .clone()
        .ok_or_else(|| internal("the VM has no project"))?;
    let nodes = call.deps().late.fleet()?.node_facts();
    let vm = Target::new_vm(project.clone(), to);
    let mut uses = vec![
        (Privilege::VmPower, source.clone()),
        (Privilege::VmCreate, vm.clone()),
        (Privilege::NodeTarget, Target::node(to, &nodes)),
    ];
    if request.switch_backend.is_some() {
        uses.push((Privilege::VmCredentials, source.clone()));
    }
    // A move brings its own disk contents, even when the image that the VM began with is gone.
    let pools: BTreeSet<_> = spec
        .disks
        .values()
        .map(|disk| disk.storage.clone())
        .collect();
    uses.extend(
        pools
            .into_iter()
            .map(|pool| (Privilege::StorageUse, Target::storage(pool, to, &nodes))),
    );
    let network = Target::network(project, to);
    if !spec.nics().is_empty() {
        uses.push((Privilege::NetworkUse, network.clone()));
    }
    if spec.reach() == Some(Reach::All)
        || spec
            .forwards()
            .any(|(_, _, forward)| !forward.host_address.is_loopback())
    {
        uses.push((Privilege::NetworkExpose, network));
    }
    if spec.nested() {
        uses.push((Privilege::VmNest, vm));
    }
    call.permit_by_hand(call.spec, source, Also::uses(&uses))
        .await
}

fn validate(request: &MoveVm) -> Result<(), Problem> {
    if let Some(switch) = &request.switch_backend {
        if request.cancel {
            return Err(invalid("cancel cannot request a backend change"));
        }
        if !switch.reset_efi && !request.dry_run {
            return Err(invalid(
                "switchBackend.resetEfi must be confirmed. Verify that the guest has an EFI fallback loader first",
            ));
        }
    }
    if request.dry_run && request.cancel {
        return Err(invalid("dryRun and cancel cannot be used together"));
    }
    Ok(())
}

pub(super) async fn move_vm(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    request: MoveVm,
) -> Result<MoveReply, Problem> {
    let source = call.found()?;
    call.screen(source).await?;
    validate(&request)?;
    let approved = call.roster()?;
    let to = destination(&call, &request)?;
    let current = call.current().await?;
    let spec = settings::of_vm(&current)?.spec;
    let permit = permit(&call, source, to, &spec, &request).await?;
    let seen = &current.metadata.resource_version;
    super::moving::run(&call, &permit, to, request, seen, &approved).await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    proof: Signed<RequestProof>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

pub(super) fn evidence(call: &Call, to: NodeId) -> Result<Evidence, Problem> {
    let caller = call.caller()?;
    let headers = call.covered_headers()?;
    let body = call.body.to_vec();
    let request: MoveVm = parse(&body)?;
    if destination(call, &request)? != to {
        return Err(VerifyError::WrongTarget.into());
    }
    let proof = if let Some(proof) = &caller.proof {
        proof.clone()
    } else {
        let on_behalf = caller.channel().ok_or(VerifyError::NotItsChannel)?;
        let now = call.deps().clock.now();
        let covered: Vec<_> = headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_bytes()))
            .collect();
        let proof = RequestProof {
            fleet: call.roster()?.fleet_id(),
            signer: SignerId::Node(call.me()),
            on_behalf: Some(on_behalf),
            target: RequestTarget::Node(call.me()),
            method: call.parts.method.to_string(),
            path_and_query: call
                .parts
                .uri
                .path_and_query()
                .ok_or(VerifyError::Malformed)?
                .to_string(),
            headers: headers_digest(&covered),
            body: BodyDigest::Blake3(Blake3::of(&body)),
            nonce: rand::random(),
            iat: now,
            exp: UnixMillis(now.0.saturating_add(MAX_PROOF_LIFETIME.0)),
        };
        Signed::sign(&proof, &*call.deps().node.signer).map_err(internal)?
    };
    Ok(Evidence {
        proof,
        headers,
        body,
    })
}

impl Evidence {
    /// The signature was for the public request to the original node. The node connection proves
    /// where it came from, but grants no rights over VMs.
    async fn original(&self, call: &Call, from: NodeId) -> Result<Call, Problem> {
        let spec = ops::VM_MOVE.spec;
        let claimed = self.proof.peek_unverified()?;
        let via = match claimed.signer {
            SignerId::Node(node) => Some(node),
            _ => None,
        };
        let peer = call.caller()?.peer;
        let mut request = Request::post(claimed.path_and_query.as_str()).extension(peer);
        for (name, value) in &self.headers {
            if !COVERED_HEADERS.contains(&name.as_str()) {
                return Err(VerifyError::Malformed.into());
            }
            request = request.header(name.as_str(), value.as_str());
        }
        let (parts, ()) = request.body(()).map_err(invalid)?.into_parts();
        let params = super::matches(spec.path, parts.uri.path()).ok_or(VerifyError::WrongTarget)?;
        let headers: Vec<_> = parts
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_bytes()))
            .collect();
        let view = RequestView {
            method: spec.method.key(),
            path_and_query: &claimed.path_and_query,
            headers: &headers,
            body: ObservedBody::Complete(&self.body),
            delivered_by: via,
        };
        let api = &call.api;
        let keys = call.deps().late.access()?.directory();
        let context = VerifyContext {
            me: from,
            keys: &*keys,
            now: call.deps().clock.now(),
            started: api.floor.started,
        };
        let verified = {
            let mut replay = api.replay.lock().unwrap_or_else(PoisonError::into_inner);
            verify_request(&self.proof, &view, &context, &mut replay)?
        };
        api.floor.cover(verified.proof().iat, false).await?;
        let caller = Caller {
            principal: verified.into_principal(),
            peer,
            proof: Some(self.proof.clone()),
            allows: Some(RequestTarget::Node(from)),
            via,
            upload: None,
            local_only: false,
        };
        let spender = Spender::of(&caller.principal, call.me()).unwrap_or(Spender::Node(from));
        let slot = api.budget.spend(spender, call.deps().clock.monotonic())?;
        Ok(Call {
            api: api.clone(),
            spec,
            caller: Some(caller),
            params,
            parts,
            body: self.body.clone().into(),
            upload: None,
            id: call.id.clone(),
            found: None,
            trail: Arc::default(),
            slot,
        })
    }
}

pub(super) async fn authorize_move(
    call: &Call,
    evidence: &Evidence,
    source: &Signed<VmRecord>,
    spec: &CompleteSpec,
) -> Result<MoveVm, Problem> {
    let record = call.record(source)?;
    if call.principal()? != &(Principal::Node { node: record.node }) || record.node == call.me() {
        return Err(VerifyError::WrongTarget.into());
    }
    let original = evidence.original(call, record.node).await?;
    original.check_kind().await?;
    original.check_conditions()?;
    let request: MoveVm = parse(&original.body)?;
    validate(&request)?;
    let path: VmPath = original.path()?;
    let query: ProjectQuery = original.query()?;
    let matches = match path.vm {
        VmRef::Id(id) => record.vm == id,
        VmRef::Name(name) => {
            name == record.name
                && query.project.unwrap_or_else(Name::default_project) == record.project.name
        }
    };
    if request.cancel || !matches || destination(&original, &request)? != call.me() {
        return Err(VerifyError::WrongTarget.into());
    }
    permit(&original, &target_of(&record), call.me(), spec, &request).await?;
    Ok(request)
}
