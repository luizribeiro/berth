//! What the spec of a VM means. Whoever decides about a VM asks here first, so that all of them
//! decide about the same one.

use berth_api::{Problem, Vm};
use berth_auth::{
    AuthContext, Lease, OwnerChain, Policy, PolicyKind, Principal, Privilege, grant_of,
};
use berth_spec::{Asker, CompleteSpec, Completed, Level, SpecChange, VmSpec, resolve, rewrite};
use berth_types::{Name, OnExpire, Reach, SettingOrigin, UniqueName};

use crate::WriteOptions;

/// The spec of a new VM with everything that nobody said.
pub fn complete(
    asked: &VmSpec,
    asker: Asker,
    policy: &Policy,
    project: &Name,
) -> Result<Completed, Problem> {
    resolve(asked, asker, &levels(policy, Some(project))).map_err(Problem::unprocessable)
}

fn levels<'a>(policy: &'a Policy, project: Option<&Name>) -> Vec<Level<'a>> {
    let project = project.and_then(|project| policy.projects.get(project));
    let project = project.map(|project| Level {
        origin: SettingOrigin::Project,
        defaults: &project.spec.defaults,
    });
    project.into_iter().collect()
}

/// The same for whoever asks. For a guest, the grant is the one that its home node will find, and the
/// VM belongs to the project of the grant, whatever the request says.
pub fn complete_for(
    context: &AuthContext<'_>,
    by: &Principal,
    asked: &VmSpec,
    project: &Name,
) -> Result<Completed, Problem> {
    let policy = context.policy;
    let Principal::Workload(who) = by else {
        return complete(asked, Asker::Person, policy, project);
    };
    let grant = grant_of(context, who, None).ok();
    // Without a grant the create is refused for that.
    let grant = grant.map(|(_, grant)| &grant.entry.spec);
    let asker = Asker::Guest {
        max_ttl_seconds: grant.map_or(u64::MAX, |grant| grant.ceilings.max_ttl_seconds),
        reach: grant.map_or(Reach::All, |grant| grant.ceilings.reach),
    };
    complete(
        asked,
        asker,
        policy,
        grant.map_or(project, |grant| &grant.project),
    )
}

/// Who asks the node that will run the VM. The home node cut what nobody said to the grant, and the
/// lease has the result.
pub fn asker(lease: Option<&Lease>) -> Asker {
    lease.map_or(Asker::Person, |lease| Asker::Guest {
        max_ttl_seconds: lease.demand.ttl_seconds.unwrap_or(u64::MAX),
        reach: lease.demand.reach,
    })
}

/// What a change needs because of the end that it gives the VM, besides the right to change it.
/// Whoever brings the end closer does what they could also do at once.
pub fn needed_for_end(old: &CompleteSpec, new: &CompleteSpec) -> Option<Privilege> {
    let end = |spec: &CompleteSpec| spec.ttl_seconds.map(|after| (after, spec.on_expire()));
    let after = new.ttl_seconds?;
    let is_later = |old: u64| old <= after;
    match (new.on_expire(), end(old)) {
        (OnExpire::Delete, Some((old, OnExpire::Delete))) if is_later(old) => None,
        (OnExpire::Delete, _) => Some(Privilege::VmDelete),
        (_, Some((old, _))) if is_later(old) => None,
        _ => Some(Privilege::VmPower),
    }
}

/// The spec of a VM after a change that its host could not carry out. How the VM ends and whether it
/// is protected concerns no host, and whoever heard that the VM lives longer relies on it. What
/// would end the VM sooner is taken back with everything else: its owner may think that nothing
/// happened. A deletion that became a stop stays one also if it comes sooner, because nothing of
/// the VM is lost with it.
pub fn after_failure(old: &Completed, new: &Completed) -> Completed {
    let mut after = old.clone();
    let is_spared = old.spec.deleted_after().is_some() && new.spec.deleted_after().is_none();
    let is_later = is_spared || needed_for_end(&old.spec, &new.spec).is_none();
    if is_later {
        after.take_end(new);
    }
    if new.spec.protected() || (is_later && !old.spec.protected()) {
        after.take_protection(new);
    }
    after
}

/// The spec that a VM would have after a change, whoever makes the change.
pub fn changed(
    stored: &Completed,
    change: SpecChange<'_>,
    owner: Option<&OwnerChain>,
    policy: &Policy,
    project: Option<&UniqueName>,
) -> Result<Completed, Problem> {
    let is_child = owner.is_some_and(|owner| owner.links().len() > 1);
    let asker = if is_child {
        Asker::Guest {
            // Whoever gives a child another end has to say when it comes, so nothing is cut.
            max_ttl_seconds: u64::MAX,
            // Its grant may allow more. Whoever knows that can say it.
            reach: Reach::Internet,
        }
    } else {
        Asker::Person
    };
    // Who writes a later project of that name has no say in what an earlier one left behind.
    let project = project.filter(|project| policy.has(PolicyKind::Project, project));
    let levels = levels(policy, project.map(|project| &project.name));
    rewrite(stored, change, asker, &levels).map_err(Problem::unprocessable)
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
    use serde_json::json;

    use super::*;

    /// Every end that somebody can choose, with every protection that goes with it.
    fn ends() -> Vec<Completed> {
        let mut ends = Vec::new();
        for (end, after) in [
            ("stop", None),
            ("stop", Some(60)),
            ("stop", Some(3600)),
            ("delete", Some(60)),
            ("delete", Some(3600)),
            ("delete", None),
        ] {
            for protected in [None, Some(false), Some(true)] {
                let spec = json!({ "onExpire": end, "ttlSeconds": after, "protected": protected });
                let spec = serde_json::from_value(spec).unwrap();
                ends.extend(resolve(&spec, Asker::Person, &[]).ok());
            }
        }
        ends
    }

    #[test]
    fn a_failed_change_ends_no_vm_sooner_than_anybody_was_told() {
        let deleted = |vm: &Completed| vm.spec.deleted_after().unwrap_or(u64::MAX);
        let ends = ends();
        assert_eq!(ends.len(), 15);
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
                let stopped = |vm: &Completed| vm.spec.ttl_seconds.unwrap_or(u64::MAX);
                assert_eq!(stopped(&after), stopped(old).max(stopped(new)), "{context}");
            }
        }
    }
}
