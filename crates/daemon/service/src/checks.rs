//! Turns the rules of an operation into the question that `authorize` answers, so that no handler can
//! leave out a rule or add one of its own.

use roost_api::{
    Named, NothingElse, OpSpec, Problem, ProblemCode, Rule, SpecUse, Touched, Touches, ops,
};
use roost_auth::{
    AccessRequest, AuthContext, Demand, Denied, Permit, Principal, Privilege, Target, Use,
    authorize, authorize_open,
};
use roost_fleet_core::VerifiedCaller;
use roost_types::{Manager, Name};

use crate::Needs;

/// What a request touches besides the target of its operation, as far as the rules ask.
pub trait Facts: Send + Sync {
    type Object: Touches;

    /// All objects that the request touches in this way, in the order of the checks. A lookup that
    /// fails has to be an error: without objects there is nothing to check.
    fn touched(&self, object: Self::Object) -> Result<Vec<Target>, Problem>;

    /// What the spec of the request names, in its order, if it has one.
    fn named(&self) -> Option<&[(SpecUse, Target)]> {
        None
    }

    /// What a new VM takes of its node, which [`Named::Everything`] asks for as well.
    fn demand(&self) -> Option<&Demand> {
        None
    }
}

/// For operations whose rules are all about their target.
impl Facts for () {
    type Object = NothingElse;

    fn touched(&self, object: NothingElse) -> Result<Vec<Target>, Problem> {
        match object {}
    }
}

/// For a new VM.
impl Facts for Needs {
    type Object = NothingElse;

    fn touched(&self, object: NothingElse) -> Result<Vec<Target>, Problem> {
        match object {}
    }

    fn named(&self) -> Option<&[(SpecUse, Target)]> {
        Some(&self.uses)
    }

    fn demand(&self) -> Option<&Demand> {
        Some(&self.demand)
    }
}

/// The objects that the facts have for a rule.
fn touched<F: Facts>(spec: &OpSpec, touched: Touched, facts: &F) -> Result<Vec<Target>, Problem> {
    let mut all = F::Object::ALL.iter().copied();
    let object = all.find(|object| object.touched() == touched);
    facts.touched(object.ok_or_else(|| unanswered(spec))?)
}

fn unanswered(spec: &OpSpec) -> Problem {
    internal(format!("nobody said what {} touches", spec.id))
}

fn internal(detail: String) -> Problem {
    Problem::new(ProblemCode::Internal, detail)
}

/// Who asks, and for whom. Without its grant or its manager a question has an answer as well, but it
/// can be another one.
#[derive(Clone, Debug)]
pub struct Asker<'a> {
    pub principal: &'a Principal,
    /// The one under which a guest creates, if anybody has said so.
    pub grant: Option<&'a Name>,
    /// For whom the caller says it manages objects.
    pub manager: Option<Manager>,
}

impl<'a> From<&'a VerifiedCaller> for Asker<'a> {
    fn from(caller: &'a VerifiedCaller) -> Self {
        Self {
            principal: caller.principal(),
            grant: caller.lease().map(|lease| &lease.grant.name),
            manager: caller.manager().cloned(),
        }
    }
}

/// Everything that has to be allowed for an operation on a target.
#[derive(Clone, Debug)]
pub struct Checks<'a> {
    spec: &'static OpSpec,
    target: &'a Target,
    uses: Vec<(Privilege, Target)>,
    demand: Option<Demand>,
}

impl<'a> Checks<'a> {
    pub fn of<F: Facts>(
        spec: &'static OpSpec,
        target: &'a Target,
        facts: &F,
    ) -> Result<Self, Problem> {
        if !spec.listed.is_empty() {
            let detail = format!("{} lists rights that no rule explains", spec.id);
            return Err(internal(detail));
        }
        let mut uses = Vec::new();
        let mut demand = None;
        for rule in spec.rules {
            match rule {
                Rule::OnTarget(privilege) => uses.push((*privilege, target.clone())),
                Rule::One(object, privilege) => {
                    let [target] = <[_; 1]>::try_from(touched(spec, *object, facts)?)
                        .map_err(|_| internal(format!("{} touches one {object:?}", spec.id)))?;
                    uses.push((*privilege, target));
                }
                Rule::Each(object, privilege) => {
                    let targets = touched(spec, *object, facts)?.into_iter();
                    uses.extend(targets.map(|target| (*privilege, target)));
                }
                Rule::Spec(part) => {
                    let named = facts.named().ok_or_else(|| unanswered(spec))?;
                    let of_part = named.iter().filter(|(used, _)| part.includes(*used));
                    uses.extend(of_part.map(|(used, target)| (used.privilege(), target.clone())));
                    // `authorize` refuses a demand that names more than it is asked about, so only a rule
                    // about everything can have one.
                    if *part == Named::Everything {
                        let all = facts.demand().ok_or_else(|| unanswered(spec))?;
                        demand = Some(all.clone());
                    }
                }
                Rule::InService(..) => {}
            }
        }
        Ok(Self::with_read(spec, target, uses, demand))
    }

    /// Nobody gets an answer with an object that they may not read.
    fn with_read(
        spec: &'static OpSpec,
        target: &'a Target,
        mut uses: Vec<(Privilege, Target)>,
        demand: Option<Demand>,
    ) -> Self {
        uses.extend(spec.reads().map(|privilege| (privilege, target.clone())));
        Self {
            spec,
            target,
            uses,
            demand,
        }
    }

    pub fn spec(&self) -> &'static OpSpec {
        self.spec
    }

    pub fn target(&self) -> &'a Target {
        self.target
    }

    pub fn uses(&self) -> &[(Privilege, Target)] {
        &self.uses
    }

    /// For the recorder of `roostd`.
    #[cfg(feature = "trace-authorization")]
    pub fn demand(&self) -> Option<&Demand> {
        self.demand.as_ref()
    }

    /// Fails only if the operation is never about such a target.
    pub fn ask(
        &self,
        context: &AuthContext<'_>,
        by: &Asker<'_>,
    ) -> Result<Result<Permit, Denied>, Problem> {
        let (spec, target) = (self.spec, self.target);
        if spec.privilege.is_none() {
            return Ok(authorize_open(context, spec.id, by.principal, target));
        }
        let privilege = spec
            .privilege_for(target.kind)
            .ok_or_else(|| internal(format!("{} is not about a {}", spec.id, target.kind)))?;
        let uses = self.uses.iter();
        let uses: Vec<_> = uses
            .map(|(privilege, target)| Use {
                privilege: *privilege,
                target,
            })
            .collect();
        let request = AccessRequest {
            op: spec.id,
            privilege,
            guest: spec.guest,
            principal: by.principal,
            target,
            uses: &uses,
            demand: self.demand.as_ref(),
            grant: by.grant,
            manager: by.manager.as_ref(),
        };
        Ok(authorize(context, &request))
    }
}

/// Whether the caller could do this at all, whatever else the request says. That is less than the
/// rules ask for, so there is no permit in the answer.
pub fn could(
    spec: &'static OpSpec,
    target: &Target,
    context: &AuthContext<'_>,
    by: &Asker<'_>,
) -> Result<Result<(), Denied>, Problem> {
    let checks = Checks::with_read(spec, target, Vec::new(), None);
    let decision = checks.ask(context, by)?;
    Ok(decision.map(|_| ()))
}

/// Whether the caller holds a right on a target, which need not exist. A policy query and no
/// operation, so there is no permit in the answer. It is put like a look at a VM.
pub fn holds(
    context: &AuthContext<'_>,
    principal: &Principal,
    target: &Target,
    privilege: Privilege,
) -> bool {
    let look = ops::VM_GET.spec;
    let request = AccessRequest {
        op: look.id,
        privilege,
        guest: look.guest,
        principal,
        target,
        uses: &[],
        demand: None,
        grant: None,
        manager: None,
    };
    authorize(context, &request).is_ok()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use roost_api::{CreateVm, SnapshotObject};
    use roost_auth::{DenyCode, NodeFacts, Nodes, Policy};
    use roost_spec::CompleteSpec;
    use roost_types::{FleetId, GiB, Labels, NodeId, Sha256, UnixMillis};
    use serde_json::{Value, json};

    use super::*;
    use crate::Ask;

    const ME: NodeId = NodeId::new([1; 16]);
    const ROOT: Principal = Principal::LocalAdmin {
        node: ME,
        uid: 0,
        manifest: None,
    };

    struct Pools(Result<Vec<&'static str>, Problem>);

    impl Facts for Pools {
        type Object = SnapshotObject;

        fn touched(&self, object: SnapshotObject) -> Result<Vec<Target>, Problem> {
            let SnapshotObject::Pool = object;
            let pools = self.0.clone()?.into_iter();
            let target = |pool: &str| Target::storage(pool.parse().unwrap(), ME, &<_>::default());
            Ok(pools.map(target).collect())
        }
    }

    /// Like `spec`, with these rules.
    fn ruled(spec: &OpSpec, rules: &'static [Rule]) -> &'static OpSpec {
        let listed = &[];
        Box::leak(Box::new(OpSpec {
            rules,
            listed,
            ..*spec
        }))
    }

    fn vm() -> Target {
        Target::new_vm("lab".parse().unwrap(), ME)
    }

    fn nodes() -> Nodes {
        let me = NodeFacts {
            id: ME,
            name: "attic".parse().unwrap(),
            labels: Labels::default(),
            pools: BTreeSet::default(),
            explicit_only: false,
        };
        BTreeMap::from([(ME, me)])
    }

    fn needs(spec: Value) -> Needs {
        let create = json!({
            "name": "web",
            "project": "lab",
            "spec": spec,
            "pins": {"debian": Sha256::of(b"debian")},
        });
        let create: CreateVm = serde_json::from_value(create).unwrap();
        let ask = Ask {
            create: &create,
            spec: &CompleteSpec::built_in(create.spec.clone()),
            me: ME,
            nodes: &nodes(),
            candidates: &[ME],
            image_sizes: &BTreeMap::from([("debian".parse().unwrap(), GiB(3))]),
            volumes: &BTreeMap::new(),
        };
        Needs::of(&ask).unwrap()
    }

    fn with_context<T>(ask: impl FnOnce(&AuthContext<'_>) -> T) -> T {
        ask(&AuthContext {
            fleet: FleetId::new([0; 16]),
            policy: &Policy::default(),
            nodes: &nodes(),
            me: ME,
            home: ME,
            now: UnixMillis(5),
        })
    }

    fn alone(principal: &Principal) -> Asker<'_> {
        Asker {
            principal,
            grant: None,
            manager: None,
        }
    }

    fn ask(checks: &Checks<'_>, principal: &Principal) -> Result<Permit, Denied> {
        with_context(|context| checks.ask(context, &alone(principal))).unwrap()
    }

    fn uses(checks: &Checks<'_>) -> Vec<String> {
        let uses = checks.uses().iter();
        uses.map(|(privilege, target)| format!("{privilege} {}", target.own))
            .collect()
    }

    #[test]
    fn rules_become_checks_in_their_order() {
        let (restore, vm) = (ops::VM_SNAPSHOT_RESTORE.spec, vm());
        let checks = Checks::of(restore, &vm, &Pools(Ok(vec!["fast", "slow"]))).unwrap();
        assert_eq!(
            uses(&checks),
            [
                "vm.configure /projects/lab",
                "vm.power /projects/lab",
                "vm.credentials /projects/lab",
                "storage.use /storage/fast",
                "storage.use /storage/slow",
            ]
        );
        let permit = ask(&checks, &ROOT).unwrap();
        assert_eq!(permit.op(), "vm.snapshot.restore");
        permit.require_also(Privilege::VmCredentials).unwrap();
    }

    #[test]
    fn a_lookup_that_failed_is_not_an_empty_answer() {
        let lost = || Problem::new(ProblemCode::Unavailable, "the VM is gone");
        let (create, vm) = (ops::VM_SNAPSHOT_CREATE.spec, vm());
        let problem = Checks::of(create, &vm, &Pools(Err(lost()))).unwrap_err();
        assert_eq!(problem.code, ProblemCode::Unavailable);
        // Whether its pools are known says nothing about who may delete a snapshot.
        let delete = ops::VM_SNAPSHOT_DELETE.spec;
        let checks = Checks::of(delete, &vm, &Pools(Err(lost()))).unwrap();
        assert_eq!(uses(&checks), ["vm.credentials /projects/lab"]);
    }

    #[test]
    fn whoever_leaves_a_rule_without_an_answer_gets_no_checks() {
        let vm = vm();
        let refused = |spec, pools: Option<Vec<&'static str>>| {
            let checks = match pools {
                Some(pools) => Checks::of(spec, &vm, &Pools(Ok(pools))),
                None => Checks::of(spec, &vm, &()),
            };
            assert_eq!(checks.unwrap_err().code, ProblemCode::Internal);
        };
        let (create, start) = (ops::VM_SNAPSHOT_CREATE.spec, ops::VM_START.spec);
        refused(create, None);
        refused(ruled(start, &[Rule::Spec(Named::Everything)]), None);
        // A right that no rule explains.
        let listed = &[Privilege::VmPower];
        refused(Box::leak(Box::new(OpSpec { listed, ..*start })), None);

        let [_, Rule::Each(pool, privilege)] = create.rules else {
            panic!("a snapshot takes a right on each pool");
        };
        let one = ruled(start, Box::leak(Box::new([Rule::One(*pool, *privilege)])));
        refused(one, Some(vec![]));
        refused(one, Some(vec!["fast", "slow"]));
        let pools = Pools(Ok(vec!["fast"]));
        let checks = Checks::of(one, &vm, &pools).unwrap();
        assert_eq!(uses(&checks)[0], "storage.use /storage/fast");
    }

    /// The answer has the VM, and nobody sees one because they may change it.
    #[test]
    fn what_an_answer_shows_is_checked_last() {
        let vm = vm();
        let checks = Checks::of(ops::VM_UNLOCK.spec, &vm, &()).unwrap();
        assert_eq!(uses(&checks), ["vm.read /projects/lab"]);
    }

    #[test]
    fn only_a_new_vm_is_compared_with_what_its_creator_may_hand_on() {
        let vm = vm();
        let from_image = needs(json!({"disks": {"root": {"source": {"image": "debian"}}}}));
        let copy = ruled(ops::VM_CLONE.spec, &[Rule::Spec(Named::ByCopy)]);
        let checks = Checks::of(copy, &vm, &from_image).unwrap();
        assert_eq!(
            uses(&checks),
            ["storage.use /storage/default", "network.use /projects/lab"]
        );
        ask(&checks, &ROOT).unwrap();

        let rights = json!({"nics": {}, "delegate": {"ceilings": {}, "privileges": []}});
        let delegates = needs(rights);
        ask(&Checks::of(copy, &vm, &delegates).unwrap(), &ROOT).unwrap();
        let create = ops::VM_CREATE.spec;
        let denied = ask(&Checks::of(create, &vm, &delegates).unwrap(), &ROOT).unwrap_err();
        assert_eq!(denied.code, DenyCode::Escalation);
    }

    /// Without its size nothing would keep a guest within its grant.
    #[test]
    fn a_new_vm_without_a_size_gets_no_checks() {
        struct Unsized;

        impl Facts for Unsized {
            type Object = NothingElse;

            fn touched(&self, object: NothingElse) -> Result<Vec<Target>, Problem> {
                match object {}
            }

            fn named(&self) -> Option<&[(SpecUse, Target)]> {
                Some(&[])
            }
        }

        let vm = vm();
        let problem = Checks::of(ops::VM_CREATE.spec, &vm, &Unsized).unwrap_err();
        assert_eq!(problem.code, ProblemCode::Internal);
        let copy = ruled(ops::VM_CLONE.spec, &[Rule::Spec(Named::ByCopy)]);
        Checks::of(copy, &vm, &Unsized).unwrap();
    }

    #[test]
    fn a_question_about_the_wrong_kind_or_from_a_stranger_gives_no_permit() {
        let (restore, vm) = (ops::VM_SNAPSHOT_RESTORE.spec, vm());
        let stranger = Principal::Node {
            node: NodeId::new([2; 16]),
        };
        let checks = Checks::of(restore, &vm, &Pools(Ok(vec!["fast"]))).unwrap();
        ask(&checks, &stranger).unwrap_err();
        with_context(|context| {
            could(restore, &vm, context, &alone(&ROOT))
                .unwrap()
                .unwrap();
            (could(restore, &vm, context, &alone(&stranger)).unwrap()).unwrap_err();
            assert!(holds(context, &ROOT, &vm, Privilege::VmPower));
            assert!(!holds(context, &stranger, &vm, Privilege::VmPower));
            let fleet = Target::fleet();
            let problem = could(restore, &fleet, context, &alone(&ROOT)).unwrap_err();
            assert_eq!(problem.code, ProblemCode::Internal);
        });
    }
}
