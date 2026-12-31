//! What the spec of a VM means. Whoever decides about a VM asks here first, so that all of them
//! decide about the same one.

use std::sync::Arc;

use roost_api::{NodeSettings, Problem, Vm};
use roost_auth::{
    AuthContext, Ceilings, Lease, OwnerChain, Policy, PolicyEntry, PolicyKind, Principal,
    Privilege, ProjectSpec, grant_of,
};
use roost_fleet_core::Roster;
use roost_spec::{
    Asker, CompleteSpec, Completed, FieldError, Level, Lifetime, SpecChange, VmSpec, code, resolve,
    rewrite,
};
use roost_types::{
    Manager, Millis, Name, Reach, SettingLimits, SettingOrigin, USUAL_CPU_WEIGHT, UniqueName,
    UnixMillis, VmDefaults,
};

use crate::{Deps, NodeConfig, WriteOptions};

/// The spec of a new VM with everything that nobody said.
pub fn complete(asked: &VmSpec, asker: Asker, levels: &[Level<'_>]) -> Result<Completed, Problem> {
    resolve(asked, asker, levels).map_err(Problem::unprocessable)
}

/// The same for the node that is asked to run the VM. The nodes need not have the same limits, or
/// not yet, so what is only too much for this one is something that it lacks, and the next one may
/// take the VM.
pub fn complete_to_run(
    asked: &VmSpec,
    asker: Asker,
    levels: &[Level<'_>],
) -> Result<Completed, Problem> {
    let is_limit = |field: &FieldError| field.code == code::OVER_LIMIT;
    resolve(asked, asker, levels).map_err(|errors| {
        if errors.iter().all(is_limit) {
            Problem::unsupported(errors)
        } else {
            Problem::unprocessable(errors)
        }
    })
}

/// Everything that counts for the VMs of this node, as of now.
pub struct Here {
    pub roster: Arc<Roster>,
    settings: Arc<NodeSettings>,
    config: Arc<NodeConfig>,
}

impl Here {
    pub fn now(deps: &Deps) -> Result<Self, Problem> {
        let fleet = deps.late.fleet()?;
        Ok(Self {
            roster: fleet.roster(),
            settings: fleet.own_settings(),
            config: deps.config.clone(),
        })
    }

    /// For a new VM of the project that has the name now.
    pub fn levels(&self, project: &Name) -> Vec<Level<'_>> {
        self.with_own(levels(self.roster.policy(), project))
    }

    /// For a VM that is there.
    pub fn levels_of(&self, made_in: &UniqueName) -> Vec<Level<'_>> {
        self.with_own(levels_of(self.roster.policy(), made_in))
    }

    fn with_own<'a>(&'a self, mut levels: Vec<Level<'a>>) -> Vec<Level<'a>> {
        let node = Level::new(
            SettingOrigin::Node,
            Some(&self.settings.defaults),
            Some(&self.config.limits),
        );
        // The project is the first.
        levels.insert(1, node);
        levels
    }
}

/// What the fleet says for a new VM of the project that has the name now, wherever it runs. The
/// limits of a project are in the settings of the fleet, so whoever may change the project cannot
/// lift them, and they stay when it is deleted and made again.
pub fn levels<'a>(policy: &'a Policy, project: &Name) -> Vec<Level<'a>> {
    with_defaults(policy, project, policy.projects.get(project))
}

/// The same for a VM that is there. Whoever writes a later project of that name has no say in what an
/// earlier one left behind. The limits count all the same, because the fleet sets them for the name.
pub fn levels_of<'a>(policy: &'a Policy, made_in: &UniqueName) -> Vec<Level<'a>> {
    let project = policy.projects.get(&made_in.name);
    let project = project.filter(|_| policy.has(PolicyKind::Project, made_in));
    with_defaults(policy, &made_in.name, project)
}

fn with_defaults<'a>(
    policy: &'a Policy,
    name: &Name,
    project: Option<&'a PolicyEntry<ProjectSpec>>,
) -> Vec<Level<'a>> {
    let fleet = policy.fleet_settings().map(|fleet| &fleet.spec);
    let limits = fleet.and_then(|fleet| fleet.project_limits.get(name));
    let defaults = project.map(|project| &project.spec.defaults);
    vec![
        Level::new(SettingOrigin::Project, defaults, limits),
        Level::new(
            SettingOrigin::Fleet,
            fleet.map(|fleet| &fleet.defaults),
            fleet.map(|fleet| &fleet.limits),
        ),
    ]
}

/// The same for whoever asks. For a guest, the grant is the one that its home node will find, and the
/// VM belongs to the project of the grant, whatever the request says.
pub fn complete_for(
    context: &AuthContext<'_>,
    by: &Principal,
    manager: Option<&Manager>,
    asked: &VmSpec,
    project: &Name,
) -> Result<Completed, Problem> {
    complete_within(context, by, manager, asked, project, |levels| levels)
}

/// The same for a request that may have made its VM before. What somebody has set since then says
/// nothing about that one, and whoever repeats the request wants to know what became of it. Only if a
/// setting is in the way, `is_made` has to find out.
pub async fn complete_or_find(
    context: &AuthContext<'_>,
    by: &Principal,
    manager: Option<&Manager>,
    asked: &VmSpec,
    project: &Name,
    is_made: impl Future<Output = Result<bool, Problem>>,
) -> Result<Completed, Problem> {
    let refused = match complete_for(context, by, manager, asked, project) {
        Err(problem) if !problem.fields.is_empty() => problem,
        done => return done,
    };
    let Ok(made) = complete_made(context, by, manager, asked, project) else {
        // It is wrong whatever the settings are.
        return Err(refused);
    };
    match is_made.await {
        Ok(true) => Ok(made),
        Ok(false) => Err(refused),
        // Most requests are new, so the setting is what the caller has to hear.
        Err(unknown) => Err(refused.with_hint(unknown.detail)),
    }
}

/// The same for a request that has made its VM. A VM that stays can have everything that one can ask
/// for without a word about its lifetime, so that is what such a request made.
fn complete_made(
    context: &AuthContext<'_>,
    by: &Principal,
    manager: Option<&Manager>,
    asked: &VmSpec,
    project: &Name,
) -> Result<Completed, Problem> {
    let stays = VmDefaults {
        persistent: Some(true),
        ..VmDefaults::default()
    };
    complete_within(context, by, manager, asked, project, |_| {
        vec![Level::new(SettingOrigin::Unknown, Some(&stays), None)]
    })
}

fn complete_within<'a>(
    context: &AuthContext<'a>,
    by: &Principal,
    manager: Option<&Manager>,
    asked: &VmSpec,
    project: &Name,
    count: impl FnOnce(Vec<Level<'a>>) -> Vec<Level<'a>>,
) -> Result<Completed, Problem> {
    let policy = context.policy;
    let Principal::Workload(who) = by else {
        return complete(asked, for_whom(manager), &count(levels(policy, project)));
    };
    let guest = |most: &Ceilings| Asker::Guest {
        persistent: most.persistent,
        max_ttl_seconds: most.max_ttl_seconds,
        reach: most.reach,
        cpu_weight: most.vm_cpu_weight,
    };
    let grant = grant_of(context, who, None).ok();
    let grant = grant.map(|(_, grant)| &grant.entry.spec);
    let Some(grant) = grant.filter(|grant| grant.privileges.contains(&Privilege::VmCreate)) else {
        // The guest may make no VM. The create is refused for that, and the guest hears of no limit.
        let uncut = Asker::Guest {
            persistent: true,
            max_ttl_seconds: u64::MAX,
            reach: Reach::All,
            cpu_weight: u16::MAX,
        };
        return complete(asked, uncut, &[]);
    };
    complete(
        asked,
        guest(&grant.ceilings),
        &count(levels(policy, &grant.project)),
    )
}

/// How long such a new VM would live on a node with these limits.
pub fn lifetime_on<'a>(
    context: &AuthContext<'a>,
    by: &Principal,
    manager: Option<&Manager>,
    asked: &VmSpec,
    project: &Name,
    limits: &'a SettingLimits,
) -> Result<Lifetime, Problem> {
    // A node has no default for that.
    let node = Level::new(SettingOrigin::Node, None, Some(limits));
    let with_node = |mut levels: Vec<_>| {
        levels.insert(1, node);
        levels
    };
    let completed = complete_within(context, by, manager, asked, project, with_node)?;
    Ok(completed.spec.lifetime())
}

/// A guest is never a manager.
fn for_whom(manager: Option<&Manager>) -> Asker {
    manager.map_or(Asker::Person, |_| Asker::Manager)
}

/// Who asks the node that will run the VM. The home node cut what nobody said to the grant, and the
/// lease has the result.
pub fn asker(lease: Option<&Lease>, manager: Option<&Manager>) -> Asker {
    lease.map_or_else(
        || for_whom(manager),
        |lease| Asker::Guest {
            persistent: lease.demand.ttl_seconds.is_none(),
            max_ttl_seconds: lease.demand.ttl_seconds.unwrap_or(u64::MAX),
            reach: lease.demand.reach,
            cpu_weight: lease.demand.cpu_weight,
        },
    )
}

/// How a change brings the end of a VM closer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoonerEnd {
    Deleted,
    Stopped,
}

impl SoonerEnd {
    /// Whoever brings the end closer does what they could also do at once.
    pub const fn privilege(self) -> Privilege {
        match self {
            Self::Deleted => Privilege::VmDelete,
            Self::Stopped => Privilege::VmPower,
        }
    }
}

/// Both, if a change does both, because either right alone would let somebody do the other.
pub fn sooner_ends(old: &CompleteSpec, new: &CompleteSpec) -> Vec<SoonerEnd> {
    let is_sooner =
        |old: Option<u64>, new: Option<u64>| new.is_some_and(|new| old.is_none_or(|old| new < old));
    let (is_deleted, is_stopped) = match (old.lifetime(), new.lifetime()) {
        (_, Lifetime::Persistent { stop_after }) => {
            let end = old.lifetime().end().map(|(after, _)| after);
            (false, is_sooner(end, stop_after))
        }
        (Lifetime::Persistent { .. }, Lifetime::Ephemeral { idle, .. }) => (true, idle.is_some()),
        (
            Lifetime::Ephemeral {
                idle,
                keep_stopped,
                delete_after,
            },
            Lifetime::Ephemeral {
                idle: new_idle,
                keep_stopped: new_keep_stopped,
                delete_after: new_delete_after,
            },
        ) => (
            is_sooner(delete_after, new_delete_after) || is_sooner(keep_stopped, new_keep_stopped),
            is_sooner(idle, new_idle),
        ),
    };
    let deleted = is_deleted.then_some(SoonerEnd::Deleted);
    let stopped = is_stopped.then_some(SoonerEnd::Stopped);
    deleted.into_iter().chain(stopped).collect()
}

/// The spec of a VM after a change that its host could not carry out. How the VM ends and whether it
/// is protected concerns no host, and whoever heard that the VM lives longer relies on it. What
/// would end the VM sooner is taken back with everything else: its owner may think that nothing
/// happened. A deletion that became a stop stays one also if it comes sooner, because nothing of
/// the VM is lost with it.
pub fn after_failure(old: &Completed, new: &Completed) -> Completed {
    let mut after = old.clone();
    let is_spared = old.spec.lifetime().is_ephemeral() && !new.spec.lifetime().is_ephemeral();
    let is_later = is_spared || sooner_ends(&old.spec, &new.spec).is_empty();
    if is_later {
        after.take_lifetime(new);
    }
    if new.spec.protected() || (is_later && !old.spec.protected()) {
        after.take_protection(new);
    }
    after
}

/// How long ago a VM was made. Another node may have made it by its own clock.
pub fn age(created_at: UnixMillis, now: UnixMillis) -> Millis {
    Millis(now.0.saturating_sub(created_at.0))
}

/// The spec that a VM of this [`age`] would have after a change, whoever makes the change.
pub fn changed(
    stored: &Completed,
    change: SpecChange<'_>,
    owner: Option<&OwnerChain>,
    levels: &[Level<'_>],
    age: Millis,
) -> Result<Completed, Problem> {
    let is_child = owner.is_some_and(|owner| owner.links().len() > 1);
    let asker = if is_child {
        Asker::Guest {
            // Whoever changes a child is a person, and gives it any lifetime that they may.
            persistent: true,
            max_ttl_seconds: u64::MAX,
            // Its grant may allow more. Whoever knows that can say it.
            reach: Reach::Internet,
            cpu_weight: USUAL_CPU_WEIGHT,
        }
    } else {
        Asker::Person
    };
    rewrite(stored, change, asker, levels, age).map_err(Problem::unprocessable)
}

/// What a whole new spec means. A manager writes what its manifest says and nothing that it read, so
/// for it a value that happens to be the default is a choice like any other.
pub fn put<'a>(spec: &'a VmSpec, options: &WriteOptions) -> SpecChange<'a> {
    if options.manager.is_some() {
        SpecChange::Declared(spec)
    } else {
        SpecChange::Put(spec)
    }
}

/// The spec of a VM as its node shows it.
pub fn of_vm(vm: &Vm) -> Result<Completed, Problem> {
    let spec = CompleteSpec::try_from(vm.spec.clone());
    Ok(Completed {
        spec: spec.map_err(|error| Problem::unprocessable(vec![error]))?,
        origins: vm.status.origins.clone(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use roost_auth::{
        Ceilings, Creator, FleetSettings, GrantResolved, GrantSpec, Nodes, PolicyObject,
        PolicySpec, ProjectSpec, WorkloadId,
    };
    use roost_types::{
        CutBy, FieldOrigin, FleetId, Incarnation, Labels, NodeId, ObjectId, OnExpire, UnixMillis,
        VmId, VmRef,
    };
    use serde_json::{Value, json};

    use super::*;

    const ME: NodeId = NodeId::new([1; 16]);
    const NOW: UnixMillis = UnixMillis(1_000);
    const FIRST: ObjectId = ObjectId::new([1; 16]);

    fn name(text: &str) -> Name {
        text.parse().unwrap()
    }

    fn put(policy: &mut Policy, called: &str, spec: PolicySpec) {
        let object = PolicyObject::new(name(called), Labels::default(), None, &spec);
        policy.put(&object.unwrap(), spec, FIRST, NOW);
    }

    fn with_settings(settings: Value) -> Policy {
        let mut policy = Policy::default();
        let settings: FleetSettings = serde_json::from_value(settings).unwrap();
        put(&mut policy, "fleet", PolicySpec::Settings(settings));
        policy
    }

    #[test]
    fn whoever_is_nearer_to_the_vm_says_what_it_gets() {
        let stop = |seconds: u32| json!({ "stop": { "gracefulTimeoutSeconds": seconds } });
        let mut policy = with_settings(json!({ "defaults": stop(300) }));
        let of_lab = ProjectSpec {
            defaults: serde_json::from_value(stop(600)).unwrap(),
            ..ProjectSpec::default()
        };
        put(&mut policy, "lab", PolicySpec::Project(of_lab));
        for (project, seconds, from) in [
            ("lab", 600, SettingOrigin::Project),
            ("default", 300, SettingOrigin::Fleet),
        ] {
            let levels = levels(&policy, &name(project));
            let vm = complete(&VmSpec::default(), Asker::Person, &levels).unwrap();
            assert_eq!(vm.spec.graceful_timeout_seconds(), seconds);
            assert_eq!(vm.origins["stop.gracefulTimeoutSeconds"].from, from);
        }
    }

    #[test]
    fn a_later_project_of_the_name_has_no_say_in_what_an_earlier_one_left() {
        let mut policy = with_settings(json!({
            "defaults": { "stop": { "gracefulTimeoutSeconds": 300 } },
            "projectLimits": { "lab": { "vm": { "vcpus": 1 } } },
        }));
        let stop = json!({ "stop": { "gracefulTimeoutSeconds": 600 } });
        let of_lab = ProjectSpec {
            defaults: serde_json::from_value(stop).unwrap(),
            ..ProjectSpec::default()
        };
        put(&mut policy, "lab", PolicySpec::Project(of_lab));
        let made_in = |id| UniqueName {
            name: name("lab"),
            id,
        };
        for (id, seconds) in [(FIRST, 600), (ObjectId::new([2; 16]), 300)] {
            let levels = levels_of(&policy, &made_in(id));
            let vm = complete(&VmSpec::default(), Asker::Person, &levels).unwrap();
            assert_eq!(vm.spec.graceful_timeout_seconds(), seconds);
            // The fleet limits whatever is in a project of that name.
            assert_eq!(vm.spec.vcpus(), 1);
        }
    }

    #[test]
    fn a_guest_hears_only_of_the_limits_of_its_grant() {
        let few = |vcpus: u16| json!({ "vm": { "vcpus": vcpus } });
        let mut policy = with_settings(json!({
            "limits": few(8), "projectLimits": { "lab": few(1), "other": few(2) },
        }));
        let vm = VmId::new(NOW, [1; 10]);
        let creator = Creator::LocalAdmin { node: ME, uid: 0 };
        let guest = Principal::Workload(WorkloadId {
            vm,
            incarnation: Incarnation::new(NOW, [1; 10]),
            node: ME,
            project: UniqueName {
                name: name("default"),
                id: FIRST,
            },
            chain: OwnerChain::new(creator.clone(), vm, ME),
        });
        let ask = |policy: &Policy, vcpus: Option<u16>| {
            let context = AuthContext {
                fleet: FleetId::new([1; 16]),
                policy,
                nodes: &Nodes::new(),
                me: ME,
                home: ME,
                now: NOW,
            };
            let spec = json!({ "cpu": { "vcpus": vcpus } });
            let spec = serde_json::from_value(spec).unwrap();
            // The project of the request says nothing for a guest.
            complete_for(&context, &guest, None, &spec, &name("other"))
        };
        // Whoever has no grant is refused for that, and not for a limit.
        assert!(ask(&policy, Some(64)).is_ok());

        let to = |privilege| GrantSpec {
            project: name("lab"),
            bind: [VmRef::Id(vm)].into(),
            privileges: [privilege].into_iter().collect(),
            ceilings: Ceilings::default(),
            expires_at: None,
        };
        let resolved = GrantResolved {
            creator,
            bound: [(vm, ME)].into(),
            images: [].into(),
        };
        let grant = |policy: &mut Policy, spec: GrantSpec| {
            let (spec, resolved) = (Box::new(spec), resolved.clone());
            put(policy, "agents", PolicySpec::Grant { spec, resolved });
        };
        grant(&mut policy, to(Privilege::VmExec));
        assert!(ask(&policy, Some(64)).is_ok());

        grant(&mut policy, to(Privilege::VmCreate));
        let refused = ask(&policy, Some(2)).unwrap_err();
        assert_eq!(
            refused.detail,
            "cpu.vcpus: the limits that the fleet has for the project allow at most 1 for one VM"
        );
        let cut = FieldOrigin {
            from: SettingOrigin::BuiltIn,
            cut_by: Some(CutBy::Project),
        };
        assert_eq!(ask(&policy, None).unwrap().origins["cpu.vcpus"], cut);

        let end = |policy: &Policy| {
            let vm = ask(policy, None).unwrap();
            vm.spec.lifetime().end()
        };
        for (persistent, expected) in [(false, Some((600, OnExpire::Delete))), (true, None)] {
            let mut spec = to(Privilege::VmCreate);
            spec.ceilings.max_ttl_seconds = 600;
            spec.ceilings.persistent = persistent;
            grant(&mut policy, spec);
            assert_eq!(end(&policy), expected);
        }

        // The project of the grant says how long the VM lives, where the grant leaves that open.
        let of_lab = json!({ "defaults": { "persistent": false, "idleTimeoutSeconds": 900 } });
        let of_lab = serde_json::from_value(of_lab).unwrap();
        put(&mut policy, "lab", PolicySpec::Project(of_lab));
        for (persistent, expected) in [
            (true, (Some(900), Some(604_800), None)),
            (false, (Some(900), None, Some(600))),
        ] {
            let mut spec = to(Privilege::VmCreate);
            spec.ceilings.max_ttl_seconds = 600;
            spec.ceilings.persistent = persistent;
            grant(&mut policy, spec);
            let lifetime = ask(&policy, None).unwrap().spec.lifetime();
            let found = (
                lifetime.idle(),
                lifetime.keep_stopped(),
                lifetime.delete_after(),
            );
            assert_eq!(found, expected);
        }
    }

    #[tokio::test]
    async fn only_a_setting_is_no_answer_to_whoever_repeats_a_request() {
        // New VMs are ephemeral without a default, too.
        for defaults in [json!({}), json!({ "persistent": false })] {
            finds_what_a_request_made(&defaults).await;
        }
    }

    async fn finds_what_a_request_made(defaults: &Value) {
        let policy =
            with_settings(json!({ "defaults": defaults, "limits": { "vm": { "vcpus": 1 } } }));
        let context = AuthContext {
            fleet: FleetId::new([1; 16]),
            policy: &policy,
            nodes: &Nodes::new(),
            me: ME,
            home: ME,
            now: NOW,
        };
        let root = Principal::LocalAdmin {
            node: ME,
            uid: 0,
            manifest: None,
        };
        let ask = async |spec: Value, is_made: Option<Result<bool, Problem>>| {
            let spec = serde_json::from_value(spec).unwrap();
            let is_made = async { is_made.expect("nobody has to ask") };
            complete_or_find(&context, &root, None, &spec, &name("lab"), is_made).await
        };
        for in_the_way in [
            json!({ "cpu": { "vcpus": 2 } }),
            json!({ "protected": true }),
            json!({ "protected": true, "cpu": { "vcpus": 2 } }),
        ] {
            let found = ask(in_the_way.clone(), Some(Ok(true))).await.unwrap();
            assert!(!found.spec.lifetime().is_ephemeral());
            assert!(found.stays_by_default());
            // It is not known which one it was.
            let origin = found.origins["persistent"].from;
            assert_eq!(origin, SettingOrigin::Unknown);
            let new = ask(in_the_way.clone(), Some(Ok(false))).await.unwrap_err();
            assert_eq!((new.fields.is_empty(), &new.hint), (false, &None));
            let unknown = Err(Problem::new(
                roost_api::ProblemCode::Unavailable,
                "attic is off",
            ));
            let unsure = ask(in_the_way, Some(unknown)).await.unwrap_err();
            assert_eq!(unsure.fields, new.fields);
            assert_eq!(unsure.hint.as_deref(), Some("attic is off"));
        }
        let plain = ask(json!({}), None).await.unwrap();
        assert!(plain.spec.lifetime().is_ephemeral());
        // Nobody can have made a VM with these.
        for wrong in [
            json!({ "cpu": { "vcpus": 0 } }),
            json!({ "persistent": false, "protected": true }),
        ] {
            assert!(!ask(wrong, None).await.unwrap_err().fields.is_empty());
        }
    }

    /// Every end that somebody can choose, with every protection that goes with it.
    fn ends() -> Vec<Completed> {
        let mut ends = Vec::new();
        for end in [
            json!({ "persistent": true }),
            json!({ "ttlSeconds": 60 }),
            json!({ "ttlSeconds": 3600 }),
            json!({ "deleteAfterSeconds": 60 }),
            json!({ "deleteAfterSeconds": 3600 }),
        ] {
            for protected in [None, Some(false), Some(true)] {
                let mut spec = end.clone();
                spec["protected"] = json!(protected);
                let spec = serde_json::from_value(spec).unwrap();
                ends.extend(resolve(&spec, Asker::Person, &[]).ok());
            }
        }
        ends
    }

    #[test]
    fn who_makes_a_vm_end_sooner_could_have_ended_it() {
        const WEEK: u64 = 604_800;
        let of = |spec: Value| {
            let spec = serde_json::from_value(spec).unwrap();
            resolve(&spec, Asker::Person, &[]).unwrap().spec
        };
        let stays = json!({ "persistent": true });
        let stops = |after: u64| json!({ "ttlSeconds": after });
        let ends = |after: u64| json!({ "deleteAfterSeconds": after });
        let idle = |idle: u64, keep: u64| json!({ "idleTimeoutSeconds": idle, "keepStoppedSeconds": keep });
        let (deleted, stopped) = (&[SoonerEnd::Deleted][..], &[SoonerEnd::Stopped][..]);
        let both = &[SoonerEnd::Deleted, SoonerEnd::Stopped][..];
        let none = &[][..];
        for (old, new, sooner) in [
            (&stays, &stays, none),
            (&stays, &stops(60), stopped),
            (&stops(60), &stops(59), stopped),
            (&stops(60), &stops(61), none),
            (&stops(60), &stays, none),
            (&stays, &ends(WEEK), deleted),
            (&stops(60), &ends(WEEK), deleted),
            (&stays, &idle(WEEK, WEEK), both),
            (&stops(60), &idle(WEEK, WEEK), both),
            (&ends(60), &ends(59), deleted),
            (&ends(60), &ends(61), none),
            (&ends(60), &stays, none),
            (&ends(60), &stops(59), stopped),
            (&ends(60), &stops(60), none),
            (&ends(60), &idle(600, WEEK), both),
            (&idle(600, 60), &ends(WEEK), deleted),
            (&idle(600, 60), &idle(600, 60), none),
            (&idle(600, 60), &idle(601, 61), none),
            (&idle(600, 60), &idle(599, 61), stopped),
            (&idle(600, 60), &idle(601, 59), deleted),
            (&idle(600, 60), &idle(599, 59), both),
            (&idle(600, 60), &stays, none),
            (&idle(600, 60), &stops(WEEK), stopped),
        ] {
            let found = sooner_ends(&of(old.clone()), &of(new.clone()));
            assert_eq!(found, sooner, "{old} to {new}");
        }
    }

    #[test]
    fn a_failed_change_ends_no_vm_sooner_than_anybody_was_told() {
        let end = |vm: &Completed| vm.spec.lifetime().end();
        let deleted = |vm: &Completed| vm.spec.lifetime().delete_after().unwrap_or(u64::MAX);
        let ends = ends();
        assert_eq!(ends.len(), 13);
        for (old, new) in ends
            .iter()
            .flat_map(|old| ends.iter().map(move |new| (old, new)))
        {
            let after = after_failure(old, new);
            let context = format!("{old:?}, {new:?}, {after:?}");
            assert_eq!(deleted(&after), deleted(old).max(deleted(new)), "{context}");
            // Still a VM that somebody could have asked for.
            let valid = resolve(&after.spec, Asker::Person, &[]);
            assert_eq!(valid.unwrap().spec, after.spec, "{context}");
            let is_protected = old.spec.protected() || new.spec.protected();
            assert_eq!(after.spec.protected(), is_protected, "{context}");
            if deleted(old) == deleted(new) {
                let stopped = |vm: &Completed| end(vm).map_or(u64::MAX, |(after, _)| after);
                assert_eq!(stopped(&after), stopped(old).max(stopped(new)), "{context}");
            }
        }
    }
}
