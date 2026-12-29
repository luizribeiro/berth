//! Each node checks the caller against its own roster before agreeing to a move.

use std::{
    collections::BTreeSet,
    sync::{Arc, PoisonError},
};

use http::Request;
use roost_api::{MoveObject, MoveReply, MoveVm, Problem, ProblemCode, ProjectQuery, VmPath, ops};
use roost_auth::{
    BodyDigest, COVERED_HEADERS, Denied, DenyCode, MAX_PROOF_LIFETIME, NodeRef, Nodes,
    ObservedBody, Permit, Principal, RequestProof, RequestTarget, RequestView, Signed, SignerId,
    Target, VerifyContext, VerifyError, headers_digest, verify_request,
};
use roost_fleet_core::VmRecord;
use roost_service::{Facts, settings};
use roost_spec::CompleteSpec;
use roost_types::{Blake3, Name, NodeId, Reach, UnixMillis, VmRef};
use serde::{Deserialize, Serialize};

use super::{
    Caller, Spender,
    call::Call,
    resolve::target_of,
    routes::{Routes, invalid, parse},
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

/// What a request to move a VM touches. Each of the two nodes finds it out by itself, from the request
/// that the caller signed and its own view of the fleet. The destination knows the VM only from the
/// source: the spec, from which it also makes the VM, and the record. If the request names the VM by its
/// id, only that record says which project it is in.
enum MoveFacts<'a> {
    /// It gives the destination nothing, and has to work after that node has left the fleet.
    Cancel,
    Arrival(Arrival<'a>),
}

/// A VM that is to be on another node.
struct Arrival<'a> {
    request: &'a MoveVm,
    source: &'a Target,
    project: &'a Name,
    to: NodeId,
    nodes: &'a Nodes,
    spec: &'a CompleteSpec,
}

impl<'a> MoveFacts<'a> {
    fn of(
        request: &'a MoveVm,
        source: &'a Target,
        to: NodeId,
        nodes: &'a Nodes,
        spec: &'a CompleteSpec,
    ) -> Result<Self, Problem> {
        if request.cancel {
            return Ok(Self::Cancel);
        }
        let project = source.project.as_ref();
        Ok(Self::Arrival(Arrival {
            request,
            source,
            project: project.ok_or_else(|| internal("the VM has no project"))?,
            to,
            nodes,
            spec,
        }))
    }
}

impl Facts for MoveFacts<'_> {
    type Object = MoveObject;

    fn touched(&self, object: MoveObject) -> Result<Vec<Target>, Problem> {
        Ok(match self {
            Self::Cancel => Vec::new(),
            Self::Arrival(arrival) => arrival.touched(object),
        })
    }
}

impl Arrival<'_> {
    fn touched(&self, object: MoveObject) -> Vec<Target> {
        let (spec, to) = (self.spec, self.to);
        let vm = Target::new_vm(self.project.clone(), to);
        let network = Target::network(self.project.clone(), to);
        let when = |is_so: bool, target| is_so.then_some(target).into_iter().collect();
        match object {
            MoveObject::NewVm => vec![vm],
            MoveObject::Destination => vec![Target::node(to, self.nodes)],
            MoveObject::Switched => {
                when(self.request.switch_backend.is_some(), self.source.clone())
            }
            // A move brings its own disk contents, even when the image that the VM began with is gone.
            MoveObject::Pool => {
                let pools = spec.disks.values().map(|disk| disk.storage.clone());
                let pools: BTreeSet<_> = pools.collect();
                let target = |pool| Target::storage(pool, to, self.nodes);
                pools.into_iter().map(target).collect()
            }
            MoveObject::Network => when(!spec.nics().is_empty(), network),
            MoveObject::OpenNetwork => {
                let mut forwards = spec.forwards();
                let is_open = forwards.any(|(_, _, open)| !open.host_address.is_loopback());
                when(is_open || spec.reach() == Some(Reach::All), network)
            }
            MoveObject::Nested => when(spec.nested(), vm),
        }
    }
}

/// Each node decides with this, about the request of the caller and its own view of the fleet.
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
    let nodes = call.deps().late.fleet()?.node_facts();
    let facts = MoveFacts::of(request, source, to, &nodes, spec)?;
    call.permit_with(source, &facts).await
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

pub(super) fn add(routes: &mut Routes) {
    routes.add(&ops::VM_MOVE, move_vm);
}

async fn move_vm(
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
    // The node that brings the request has no rights over VMs, so from here on `call` is the one that
    // somebody signed.
    let call = evidence.original(call, record.node).await?;
    call.check_kind().await?;
    call.check_conditions()?;
    let request: MoveVm = parse(&call.body)?;
    validate(&request)?;
    let path: VmPath = call.path()?;
    let query: ProjectQuery = call.query()?;
    let matches = match path.vm {
        VmRef::Id(id) => record.vm == id,
        VmRef::Name(name) => {
            name == record.name
                && query.project.unwrap_or_else(Name::default_project) == record.project.name
        }
    };
    if request.cancel || !matches || destination(&call, &request)? != call.me() {
        return Err(VerifyError::WrongTarget.into());
    }
    permit(&call, &target_of(&record), call.me(), spec, &request).await?;
    Ok(request)
}

#[cfg(test)]
mod tests {
    use roost_auth::{Creator, NodeFacts, OwnerChain};
    use roost_service::Checks;
    use roost_spec::Asker;
    use roost_types::{Labels, ObjectId, UniqueName, VmId};
    use serde_json::{Value, json};

    use super::*;

    const HOME: NodeId = NodeId::new([1; 16]);
    const ATTIC: NodeId = NodeId::new([2; 16]);

    fn nodes() -> Nodes {
        let node = |(id, name): (NodeId, &str)| {
            let facts = NodeFacts {
                id,
                name: name.parse().unwrap(),
                labels: Labels::default(),
                pools: [].into(),
                explicit_only: false,
            };
            (id, facts)
        };
        [(HOME, "home"), (ATTIC, "attic")].map(node).into()
    }

    /// A VM of the project `lab` on `home`.
    fn web() -> Target {
        let vm = VmId::new(UnixMillis(5), [5; 10]);
        let project = UniqueName {
            name: "lab".parse().unwrap(),
            id: ObjectId::new([1; 16]),
        };
        let root = Creator::LocalAdmin { node: HOME, uid: 0 };
        Target::vm(vm, HOME, project, OwnerChain::new(root, vm, HOME))
    }

    /// A request to `attic` that says this, and the spec of a small VM with this in it.
    fn asked(request: &Value, spec: &Value) -> (MoveVm, CompleteSpec) {
        let mut wanted = json!({ "to": "attic" });
        let mut bare = json!({ "cpu": { "nested": false }, "disks": {}, "nics": {} });
        for (all, more) in [(&mut wanted, request), (&mut bare, spec)] {
            let more = more.as_object().unwrap().clone();
            all.as_object_mut().unwrap().extend(more);
        }
        let spec = serde_json::from_value(bare).unwrap();
        let spec = settings::complete(&spec, Asker::Person, &[]).unwrap().spec;
        (serde_json::from_value(wanted).unwrap(), spec)
    }

    /// What is checked besides `vm.configure`, and at which node.
    fn checks(request: &Value, spec: &Value) -> Vec<String> {
        let (source, nodes) = (web(), nodes());
        let (request, spec) = asked(request, spec);
        let facts = MoveFacts::of(&request, &source, ATTIC, &nodes, &spec).unwrap();
        let checks = Checks::of(ops::VM_MOVE.spec, &source, &facts).unwrap();
        let check = |(privilege, target): &(_, Target)| {
            let node = &nodes[&target.node.unwrap()].name;
            let own = target
                .own
                .to_string()
                .replace(&source.own.to_string(), "VM");
            format!("{privilege} on {own} at {node}")
        };
        checks.uses().iter().map(check).collect()
    }

    #[test]
    fn a_move_asks_for_what_the_vm_takes_there_and_for_nothing_else() {
        let nic = |nic: Value| json!({ "nics": { "lan": nic } });
        let forward = |host: &str| {
            let forward = json!({ "guestPort": 80, "hostAddress": host });
            nic(json!({ "reach": "internet", "forwards": { "web": forward } }))
        };
        let blank = |pool: &str| json!({ "source": "blank", "size": 1, "storage": pool });
        let disks = json!({ "disks": {
            "a": blank("slow"),
            "b": { "source": { "volume": "data" } },
            "c": blank("fast"),
            "d": blank("slow"),
        } });
        let network = "network.use on /projects/lab at attic";
        let open = "network.expose on /projects/lab at attic";
        let nothing = json!({});
        for (request, spec, more) in [
            (&nothing, nothing.clone(), &[][..]),
            (&json!({ "dryRun": true }), nothing.clone(), &[]),
            (
                &json!({ "switchBackend": { "to": "qemu", "resetEfi": true } }),
                nothing.clone(),
                &["vm.credentials on VM at home"],
            ),
            (
                &nothing,
                disks,
                &[
                    "storage.use on /storage/default at attic",
                    "storage.use on /storage/fast at attic",
                    "storage.use on /storage/slow at attic",
                ],
            ),
            (&nothing, nic(json!({ "reach": "internet" })), &[network]),
            (&nothing, nic(json!({ "reach": "lan" })), &[network]),
            (&nothing, nic(json!({ "reach": "all" })), &[network, open]),
            (&nothing, forward("127.0.0.1"), &[network]),
            (&nothing, forward("0.0.0.0"), &[network, open]),
            (
                &nothing,
                json!({ "cpu": { "nested": true } }),
                &["vm.nest on /projects/lab at attic"],
            ),
        ] {
            let always = [
                "vm.power on VM at home",
                "vm.create on /projects/lab at attic",
                "node.target on /nodes/attic at attic",
            ];
            let expected: Vec<_> = always.iter().chain(more).copied().collect();
            assert_eq!(checks(request, &spec), expected, "{request} {spec}");
        }
    }

    #[test]
    fn giving_up_a_move_asks_for_nothing_at_the_destination() {
        let everything = json!({
            "cpu": { "nested": true },
            "disks": { "a": { "source": "blank", "size": 1 } },
            "nics": { "lan": { "reach": "all" } },
        });
        let checks = checks(&json!({ "cancel": true }), &everything);
        assert_eq!(checks, ["vm.power on VM at home"]);
    }

    /// Without the project nobody knows what to ask for at the destination, which is not the same as
    /// asking for nothing.
    #[test]
    fn a_vm_without_a_project_cannot_move() {
        let unknown = Target {
            project: None,
            ..web()
        };
        let ask = |request: &Value| {
            let (request, spec) = asked(request, &json!({}));
            MoveFacts::of(&request, &unknown, ATTIC, &nodes(), &spec).map(drop)
        };
        assert_eq!(ask(&json!({})).unwrap_err().code, ProblemCode::Internal);
        ask(&json!({ "cancel": true })).unwrap();
    }
}
