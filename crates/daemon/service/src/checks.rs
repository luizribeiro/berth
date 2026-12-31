//! Turns the rules of an operation into the question that `authorize` answers, so that no handler can
//! leave out a rule or add one of its own.

use roost_api::{
    Count, Named, NothingElse, ObjectFamily, ObjectRights, OpSpec, Problem, ProblemCode, Rule, ops,
};
use roost_auth::{
    AccessRequest, AuthContext, Demand, Denied, Permit, Principal, Privilege, Target, Use,
    authorize, authorize_open,
};
use roost_fleet_core::VerifiedCaller;
use roost_types::{Manager, Name};

use crate::{Needs, SpecTargets};

/// What a request touches, as far as the rules of its operation ask. Usually a closure with an
/// exhaustive match, so a new object does not compile until somebody finds its targets.
pub trait Facts<O: ObjectFamily>: Send + Sync {
    /// The targets that an object stands for in this request, in the order of the checks. A lookup
    /// that fails has to be an error: without targets there is nothing to check.
    fn targets(&self, object: O) -> Result<Vec<Target>, Problem>;

    /// What the spec of the request names, if it has one.
    fn named(&self) -> Option<&SpecTargets> {
        None
    }

    /// What a new VM takes of its node, which [`Named::Everything`] asks for as well.
    fn demand(&self) -> Option<&Demand> {
        None
    }
}

impl<O, F> Facts<O> for F
where
    O: ObjectFamily,
    F: Fn(O) -> Result<Vec<Target>, Problem> + Send + Sync,
{
    fn targets(&self, object: O) -> Result<Vec<Target>, Problem> {
        self(object)
    }
}

/// For operations whose rules are all about their target.
impl Facts<NothingElse> for () {
    fn targets(&self, object: NothingElse) -> Result<Vec<Target>, Problem> {
        match object {}
    }
}

/// What the spec names, and the objects that the request touches besides.
impl<O: ObjectFamily, F: Facts<O>> Facts<O> for (SpecTargets, F) {
    fn targets(&self, object: O) -> Result<Vec<Target>, Problem> {
        self.1.targets(object)
    }

    fn named(&self) -> Option<&SpecTargets> {
        Some(&self.0)
    }
}

/// For a new VM.
impl Facts<NothingElse> for Needs {
    fn targets(&self, object: NothingElse) -> Result<Vec<Target>, Problem> {
        match object {}
    }

    fn named(&self) -> Option<&SpecTargets> {
        Some(&self.uses)
    }

    fn demand(&self) -> Option<&Demand> {
        Some(&self.demand)
    }
}

/// For an object that a request touches only when something is so.
pub fn when(is_so: bool, target: &Target) -> Vec<Target> {
    is_so.then(|| target.clone()).into_iter().collect()
}

fn unanswered(spec: &OpSpec) -> Problem {
    internal(format!("nobody said what {} touches", spec.id))
}

fn internal(detail: String) -> Problem {
    Problem::new(ProblemCode::Internal, detail)
}

fn targets_of<O: ObjectFamily>(
    spec: &OpSpec,
    object: &ObjectRights,
    target: &Target,
    facts: &impl Facts<O>,
) -> Result<Vec<Target>, Problem> {
    let mut family = O::ALL.iter().zip(O::RIGHTS);
    let (found, _) = (family.find(|(_, its)| *its == object)).ok_or_else(|| unanswered(spec))?;
    let targets = facts.targets(*found)?;
    let fits = match object.count {
        Count::One => targets.len() == 1,
        Count::Any => true,
        Count::Itself => targets.is_empty() || targets.iter().eq([target]),
    };
    if !fits {
        let detail = format!("{} has other targets than {object:?}", spec.id);
        return Err(internal(detail));
    }
    Ok(targets)
}

/// Fails if the facts have something that no rule asks about, because then nobody asks for its rights.
fn all_ruled<O: ObjectFamily>(spec: &OpSpec, facts: &impl Facts<O>) -> Result<(), Problem> {
    let is_ruled = |object| {
        let about = |rule: &Rule| matches!(rule, Rule::Objects(all) if all.contains(object));
        spec.rules.iter().any(about)
    };
    let names_spec = |rule: &Rule| matches!(rule, Rule::Spec(_));
    let mut has_more = facts.named().is_some() && !spec.rules.iter().any(names_spec);
    has_more |= !O::RIGHTS.is_empty() && !O::RIGHTS.iter().any(is_ruled);
    for (object, its) in O::ALL.iter().zip(O::RIGHTS) {
        has_more = has_more || !is_ruled(its) && !facts.targets(*object)?.is_empty();
    }
    if has_more {
        let detail = format!("{} touches something that no rule is about", spec.id);
        return Err(internal(detail));
    }
    Ok(())
}

/// Who asks, and for whom. Without its grant or its manager a question has an answer as well, but it
/// can be another one.
#[derive(Clone, Debug)]
pub struct Requester<'a> {
    pub principal: &'a Principal,
    /// The one under which a guest creates, if anybody has said so.
    pub grant: Option<&'a Name>,
    /// For whom the caller says it manages objects.
    pub manager: Option<Manager>,
}

impl<'a> From<&'a VerifiedCaller> for Requester<'a> {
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
    pub fn of<O: ObjectFamily>(
        spec: &'static OpSpec,
        target: &'a Target,
        facts: &impl Facts<O>,
    ) -> Result<Self, Problem> {
        all_ruled(spec, facts)?;
        let mut uses = Vec::new();
        let mut demand = None;
        for rule in spec.checks() {
            match rule {
                Rule::OnTarget(privilege) => uses.push((privilege, target.clone())),
                Rule::Objects(all) => {
                    for object in all {
                        let targets = targets_of(spec, object, target, facts)?;
                        for right in object.rights {
                            uses.extend(targets.iter().map(|target| (*right, target.clone())));
                        }
                    }
                }
                Rule::Spec(part) => {
                    let named = facts.named().ok_or_else(|| unanswered(spec))?;
                    let of_part = named.iter().filter(|(used, _)| part.includes(*used));
                    uses.extend(of_part.map(|(used, target)| (used.privilege(), target.clone())));
                    // `authorize` refuses a demand that names more than it is asked about, so only a rule
                    // about everything can have one.
                    if part == Named::Everything {
                        let all = facts.demand().ok_or_else(|| unanswered(spec))?;
                        demand = Some(all.clone());
                    }
                }
                Rule::Outside(..) => {}
            }
        }
        Ok(Self {
            spec,
            target,
            uses,
            demand,
        })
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

    /// Fails only if the operation is never about such a target.
    pub fn ask(
        &self,
        context: &AuthContext<'_>,
        by: &Requester<'_>,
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
    by: &Requester<'_>,
) -> Result<Result<(), Denied>, Problem> {
    // Nobody gets an answer with an object that they may not read.
    let read = spec.reads().map(|privilege| (privilege, target.clone()));
    let checks = Checks {
        spec,
        target,
        uses: read.into_iter().collect(),
        demand: None,
    };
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

    use roost_api::{Asked, BackupObject, ChangeObject, CreateVm, RenameObject, SnapshotObject};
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

    fn pools(found: Result<Vec<&'static str>, Problem>) -> impl Facts<SnapshotObject> {
        move |SnapshotObject::Pool| {
            let target = |pool: &str| Target::storage(pool.parse().unwrap(), ME, &<_>::default());
            Ok(found.clone()?.into_iter().map(target).collect())
        }
    }

    /// Like `spec`, with these rules.
    fn ruled(spec: &OpSpec, rules: &'static [Rule]) -> &'static OpSpec {
        Box::leak(Box::new(OpSpec { rules, ..*spec }))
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

    fn alone(principal: &Principal) -> Requester<'_> {
        Requester {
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
        let checks = Checks::of(restore, &vm, &pools(Ok(vec!["fast", "slow"]))).unwrap();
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
        let problem = Checks::of(create, &vm, &pools(Err(lost()))).unwrap_err();
        assert_eq!(problem.code, ProblemCode::Unavailable);
    }

    #[test]
    fn whoever_leaves_a_rule_without_an_answer_gets_no_checks() {
        let vm = vm();
        let refused = |spec| {
            let problem = Checks::of(spec, &vm, &()).unwrap_err();
            assert_eq!(problem.code, ProblemCode::Internal);
        };
        let (create, start) = (ops::VM_SNAPSHOT_CREATE.spec, ops::VM_START.spec);
        refused(create);
        refused(ruled(start, &[Rule::Spec(Named::Everything)]));

        let rename = |projects| {
            let facts = move |RenameObject::Project| Ok(vec![self::vm(); projects]);
            Checks::of(ops::VM_RENAME.spec, &vm, &facts)
        };
        for wrong in [0, 2] {
            let problem = rename(wrong).unwrap_err();
            assert_eq!(problem.code, ProblemCode::Internal);
        }
        let asked = uses(&rename(1).unwrap());
        assert!(asked.contains(&"vm.create /projects/lab".into()));
    }

    /// Such an operation would never ask for the right that the object takes.
    #[test]
    fn facts_that_no_rule_asks_for_give_no_checks() {
        let vm = vm();
        let refused = |checks: Result<Checks<'_>, Problem>| {
            assert_eq!(checks.unwrap_err().code, ProblemCode::Internal);
        };
        let start = ops::VM_START.spec;
        // Even while the request touches nothing of the family, so that any test finds it.
        refused(Checks::of(start, &vm, &pools(Ok(Vec::new()))));
        refused(Checks::of(start, &vm, &(SpecTargets::nothing_named(), ())));

        // `Switched`, and none of the others.
        const SWITCHED: &[Rule] = &[Rule::Objects(&[ChangeObject::RIGHTS[0]])];
        let one = ruled(start, SWITCHED);
        let touching = |wanted: &'static [ChangeObject]| {
            let facts = |object| Ok(when(wanted.contains(&object), &vm));
            Checks::of(one, &vm, &facts).map(|checks| uses(&checks))
        };
        assert_eq!(touching(&[]).unwrap(), [""; 0]);
        let switched = touching(&[ChangeObject::Switched]).unwrap();
        assert_eq!(
            switched,
            ["vm.power /projects/lab", "vm.credentials /projects/lab"]
        );
        let problem = touching(&[ChangeObject::Switched, ChangeObject::Opened]).unwrap_err();
        assert_eq!(problem.code, ProblemCode::Internal);
    }

    #[test]
    fn an_object_that_is_the_target_is_no_other_one() {
        let vm = vm();
        let backup = |found: Vec<Target>| {
            let facts = move |BackupObject::Stopped| Ok(found.clone());
            Checks::of(ops::VM_BACKUP.spec, &vm, &facts).map(|checks| uses(&checks))
        };
        assert_eq!(backup(Vec::new()).unwrap(), [""; 0]);
        assert_eq!(
            backup(vec![self::vm()]).unwrap(),
            ["vm.power /projects/lab"]
        );
        for wrong in [vec![Target::fleet()], vec![self::vm(), self::vm()]] {
            assert_eq!(backup(wrong).unwrap_err().code, ProblemCode::Internal);
        }
    }

    /// The answer has the VM, and nobody sees one because they may change it.
    #[test]
    fn what_an_answer_shows_is_checked_last() {
        let vm = vm();
        let checks = Checks::of(ops::VM_UNLOCK.spec, &vm, &()).unwrap();
        assert_eq!(uses(&checks), ["vm.read /projects/lab"]);
    }

    /// The API document has [`OpSpec::asks_for`], and whoever is refused hears of the first.
    #[test]
    fn a_right_is_listed_where_it_is_first_asked_for() {
        const POWER: &[Rule] = &[Rule::OnTarget(Privilege::VmPower)];
        const READ_TOO: &[Rule] = &[
            Rule::OnTarget(Privilege::VmRead),
            Rule::Outside(Asked::Right(Privilege::VmExec, "something else")),
            Rule::OnTarget(Privilege::VmPower),
        ];
        let vm = vm();
        let with = |rules| {
            let spec = ruled(ops::VM_UNLOCK.spec, rules);
            let checks = Checks::of(spec, &vm, &()).unwrap();
            (uses(&checks), spec.asks_for())
        };
        let (asked, listed) = with(POWER);
        assert_eq!(asked, ["vm.power /projects/lab", "vm.read /projects/lab"]);
        assert_eq!(listed, [Privilege::VmPower, Privilege::VmRead]);

        let (asked, listed) = with(READ_TOO);
        let expected = [
            "vm.read /projects/lab",
            "vm.power /projects/lab",
            "vm.read /projects/lab",
        ];
        assert_eq!(asked, expected);
        let expected = [Privilege::VmRead, Privilege::VmPower, Privilege::VmExec];
        assert_eq!(listed, expected);
    }

    #[test]
    fn only_a_new_vm_is_compared_with_what_its_creator_may_hand_on() {
        let vm = vm();
        let from_image = needs(json!({
            "persistent": true, "disks": { "root": { "source": { "image": "debian" } } },
        }));
        let copy = ruled(ops::VM_CLONE.spec, &[Rule::Spec(Named::ByCopy)]);
        let checks = Checks::of(copy, &vm, &from_image).unwrap();
        let expected = [
            "storage.use /storage/default",
            "network.use /projects/lab",
            "vm.persist /projects/lab",
        ];
        assert_eq!(uses(&checks), expected);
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
        let (vm, unsized_vm) = (vm(), (SpecTargets::nothing_named(), ()));
        let problem = Checks::of(ops::VM_CREATE.spec, &vm, &unsized_vm).unwrap_err();
        assert_eq!(problem.code, ProblemCode::Internal);
        let copy = ruled(ops::VM_CLONE.spec, &[Rule::Spec(Named::ByCopy)]);
        Checks::of(copy, &vm, &unsized_vm).unwrap();
    }

    #[test]
    fn a_question_about_the_wrong_kind_or_from_a_stranger_gives_no_permit() {
        let (restore, vm) = (ops::VM_SNAPSHOT_RESTORE.spec, vm());
        let stranger = Principal::Node {
            node: NodeId::new([2; 16]),
        };
        let checks = Checks::of(restore, &vm, &pools(Ok(vec!["fast"]))).unwrap();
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
