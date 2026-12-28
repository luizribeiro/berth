//! Writes down what each decision was asked, so that a migration of the declarations can show that
//! nothing else is asked than before. Only for synthetic fixtures, and gone with the migration.

#[cfg(not(feature = "trace-authorization"))]
pub(super) use idle::{deny, lease, open, question, right};
#[cfg(feature = "trace-authorization")]
pub(super) use recorder::{deny, lease, open, question, right};
use roost_auth::Principal;
use roost_types::{Manager, Name};

#[cfg(all(feature = "trace-authorization", not(debug_assertions)))]
compile_error!("only tests write their decisions down, so no release is built with this");

#[derive(Clone, Copy, Debug)]
pub(super) enum Phase {
    /// The service gets this permit.
    Permit,
    /// Only decides which error the caller sees.
    Screen,
    /// One object of a list.
    May,
}

/// Who asks, and for whom. What `authorize` gets is recorded from here and not from the call, because
/// a manager that got lost on the way there has to make a difference.
#[cfg_attr(
    not(feature = "trace-authorization"),
    expect(dead_code, reason = "only the recorder reads it")
)]
#[derive(Clone, Copy)]
pub(super) struct Asker<'a> {
    pub principal: &'a Principal,
    pub grant: Option<&'a Name>,
    pub manager: Option<&'a Manager>,
}

#[cfg(not(feature = "trace-authorization"))]
mod idle {
    use roost_api::OpSpec;
    use roost_auth::{AccessRequest, Denied, Permit, Privilege, Target};
    use roost_types::Name;

    use super::{super::call::Call, Asker, Phase};

    type Decision = Result<Permit, Denied>;

    pub fn question(_: &Call, _: Phase, _: &'static OpSpec, _: &AccessRequest<'_>, _: &Decision) {}

    pub fn open(_: &Call, _: Phase, _: &'static OpSpec, _: Asker<'_>, _: &Target, _: &Decision) {}

    pub fn deny(_: &Call, _: &Target, _: &Denied) {}

    pub fn lease(_: &Call, _: Option<&Name>, _: &Decision) {}

    pub fn right(_: &Call, _: Privilege, _: &Target, _: bool) {}
}

#[cfg(feature = "trace-authorization")]
mod recorder {
    use std::{collections::BTreeSet, env, fs::OpenOptions, io::Write as _, path::Path};

    use roost_api::{OpSpec, PayloadKind};
    use roost_auth::{
        AccessRequest, AllowReason, Demand, Denied, Permit, Principal, Privilege, Target, UserVia,
    };
    use roost_types::{Name, NodeId};
    use serde_json::Value;

    use super::{
        super::call::{Call, describe},
        Asker, Phase,
    };

    type Decision = Result<Permit, Denied>;

    /// Answers of `authorize`.
    pub fn question(
        call: &Call,
        phase: Phase,
        spec: &'static OpSpec,
        request: &AccessRequest<'_>,
        decision: &Decision,
    ) {
        let by = Asker {
            principal: request.principal,
            grant: request.grant,
            manager: request.manager,
        };
        let demand = request.demand.map(|demand| capacity(call, demand));
        let answer = match (phase, decision) {
            (Phase::Permit, _) | (_, Err(_)) => verdict(decision),
            // Nobody gets to see why a preliminary answer was yes.
            (Phase::Screen | Phase::May, Ok(_)) => "allow".to_owned(),
        };
        let target = request.target;
        let demand = demand.unwrap_or_default();
        let uses: Vec<_> = request
            .uses
            .iter()
            .map(|used| (used.privilege, used.target.clone()))
            .collect();
        asked(call, phase, by, spec, target, &uses, &demand, &answer);
    }

    /// Answers of `authorize_open`.
    pub fn open(
        call: &Call,
        phase: Phase,
        spec: &'static OpSpec,
        by: Asker<'_>,
        target: &Target,
        decision: &Decision,
    ) {
        let answer = match (phase, decision) {
            (Phase::Permit, _) | (_, Err(_)) => verdict(decision),
            (Phase::Screen | Phase::May, Ok(_)) => "allow".to_owned(),
        };
        asked(call, phase, by, spec, target, &[], "", &answer);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one line has all of it, and nothing else would use a type for that"
    )]
    fn asked(
        call: &Call,
        phase: Phase,
        by: Asker<'_>,
        spec: &OpSpec,
        target: &Target,
        uses: &[(Privilege, Target)],
        demand: &str,
        answer: &str,
    ) {
        let privilege = spec.privilege_for(target.kind);
        let privilege = privilege.map_or("nothing", |privilege| privilege.key());
        let uses = uses.iter().map(|(privilege, used)| match used == target {
            true => privilege.to_string(),
            false => format!("{privilege} on {}", object(call, used)),
        });
        let uses = uses.collect::<Vec<_>>().join(", ");
        // `authorize_open` gets neither.
        let is_open = spec.privilege.is_none();
        let grant = by.grant.filter(|_| !is_open);
        let grant = grant.map(|grant| format!(" with grant {grant}"));
        let manager = by.manager.filter(|_| !is_open);
        let manager = manager.map(|manager| format!(" as {manager}"));
        // An open stream asks again whenever something changes. How often depends on the timing, so
        // the script takes only the last answer.
        let how = match (phase, spec.reply) {
            (Phase::May, PayloadKind::Upgrade) => "Still".to_owned(),
            _ => format!("{phase:?}"),
        };
        let what = format!(
            "{privilege} on {} [{uses}]{demand}{}{}",
            object(call, target),
            grant.unwrap_or_default(),
            manager.unwrap_or_default(),
        );
        let how = format!("{} {how}", spec.id);
        write(call, by.principal, &how, &what, answer);
    }

    /// What a handler refuses by itself. A refused screen is here as well, below its question.
    pub fn deny(call: &Call, target: &Target, denied: &Denied) {
        let (how, verdict) = (
            format!("{} Deny", call.spec.id),
            format!("{:?}", denied.code),
        );
        write_own(call, &how, &object(call, target), &verdict);
    }

    /// Answers of `authorize_lease`, which finds the grant by itself if the guest names none.
    pub fn lease(call: &Call, named: Option<&Name>, decision: &Decision) {
        let target = decision.as_ref();
        let target = target.map_or("no grant".to_owned(), |permit| {
            object(call, permit.target())
        });
        let named = named.map(|grant| format!(" with grant {grant}"));
        let what = format!("{target}{}", named.unwrap_or_default());
        write_own(call, "noderpc.lease Permit", &what, &verdict(decision));
    }

    /// Whether the caller has a right that only decides what an answer shows.
    pub fn right(call: &Call, privilege: Privilege, target: &Target, has: bool) {
        let what = format!("{privilege} on {}", object(call, target));
        let verdict = if has { "yes" } else { "no" };
        write_own(call, &format!("{} Has", call.spec.id), &what, verdict);
    }

    fn verdict(decision: &Decision) -> String {
        match decision {
            Ok(permit) => match permit.reason() {
                AllowReason::Acl { entry } => format!("allow by acl {entry}"),
                AllowReason::Grant { grant } => format!("allow by grant {grant}"),
                reason => format!("allow by {reason:?}"),
            },
            Err(denied) => format!("{:?}", denied.code),
        }
    }

    /// Only another node than this one is worth the space.
    fn at(call: &Call, node: Option<NodeId>) -> String {
        let other = node.filter(|node| *node != call.me());
        other.map_or_else(String::new, |node| format!(" at {node}"))
    }

    fn who(call: &Call, principal: &Principal) -> String {
        let who = match principal {
            Principal::User { user, via } => match via {
                UserVia::Device(device) => format!("{user} with {device}"),
                UserVia::LocalSocket { node, .. } => {
                    format!("{user} on a socket{}", at(call, Some(*node)))
                }
            },
            Principal::Token { name, owner, .. } => format!("token {name} of {owner}"),
            Principal::Service { name, node } => {
                format!("service {name}{}", at(call, Some(*node)))
            }
            Principal::LocalAdmin { node, manifest, .. } => {
                let manifest = manifest.as_ref().map(|manifest| format!(" for {manifest}"));
                format!(
                    "root{}{}",
                    at(call, Some(*node)),
                    manifest.unwrap_or_default()
                )
            }
            Principal::Workload(guest) => {
                format!("guest {}{}", guest.vm, at(call, Some(guest.node)))
            }
            Principal::Node { node } => format!("node {node}"),
        };
        match call.caller().ok().and_then(|caller| caller.via) {
            Some(node) => format!("{who} through {node}"),
            None => who,
        }
    }

    /// What tells one target from another. Its constructor makes the rest out of this.
    fn object(call: &Call, target: &Target) -> String {
        let own = describe(target);
        let mut text = format!("{} {own}", target.kind);
        let project = target.project.as_ref();
        let project = project.filter(|project| own != format!("/projects/{project}"));
        if let Some(project) = project {
            text += &format!(" in {project}");
        }
        text += &at(call, target.node);
        if let Some(manager) = &target.managed_by {
            text += &format!(" of {manager}");
        }
        let links = target.chain.iter().flat_map(|chain| chain.links());
        for parent in links.filter(|link| Some(link.vm) != target.vm) {
            text += &format!(" under {}", parent.vm);
        }
        if target.temporary {
            text += " for a time";
        }
        text
    }

    /// Without what the VM does not need, and without the time that is left, which is never the same.
    fn capacity(call: &Call, demand: &Demand) -> String {
        let Ok(Value::Object(mut all)) = serde_json::to_value(demand) else {
            return " for something".to_owned();
        };
        if demand.ttl_seconds.is_some() {
            all.insert("ttlSeconds".to_owned(), "some".into());
        }
        // They come in the order of their ids.
        let facts = call.roster().ok().map(|roster| roster.facts().clone());
        let name = |node: &NodeId| match facts.as_ref().and_then(|facts| facts.get(node)) {
            Some(facts) => facts.name.to_string(),
            None => node.to_string(),
        };
        let nodes: BTreeSet<_> = demand.nodes.iter().map(name).collect();
        all.insert("nodes".to_owned(), nodes.into_iter().collect());
        let is_nothing = |value: &Value| match value {
            Value::Null => true,
            Value::Bool(value) => !value,
            Value::Number(value) => value.as_u64() == Some(0),
            Value::String(value) => value.is_empty(),
            Value::Array(value) => value.is_empty(),
            Value::Object(value) => value.is_empty(),
        };
        let needed = all.iter().filter(|(_, value)| !is_nothing(value));
        let needed = needed.map(|(field, value)| format!(" {field}={value}"));
        format!(" for{}", needed.collect::<String>().replace('"', ""))
    }

    /// For what is always about the caller.
    fn write_own(call: &Call, how: &str, what: &str, verdict: &str) {
        let principal = call.principal().expect("only a caller is refused");
        write(call, principal, how, what, verdict);
    }

    /// Each test is a process of its own and has a file of its own, in the order of its decisions.
    fn write(call: &Call, principal: &Principal, how: &str, what: &str, verdict: &str) {
        let Some(directory) = env::var_os("ROOST_TRACE_AUTHORIZATION") else {
            return;
        };
        let test = env::var("NEXTEST_TEST_NAME").expect("only nextest runs this");
        // For an operation that consists of others.
        let within = match how.split_once(' ') {
            Some((op, _)) if op != call.spec.id => format!(" within {}", call.spec.id),
            _ => String::new(),
        };
        let who = who(call, principal);
        let line = format!("decision\t{how}{within} {who}: {what}\t{verdict}\n");
        let mut options = OpenOptions::new();
        let file = options.append(true).create(true);
        let file = file.open(Path::new(&directory).join(test));
        let written = file.and_then(|mut file| file.write_all(line.as_bytes()));
        written.expect("a decision that is not written down would look like one that nobody made");
    }
}
