//! Reads and writes one object of the policy.

use std::{collections::BTreeMap, sync::Arc};

use roost_api::{Applied, Problem, ProblemCode, RevokeQuery, RevokedKey, ops};
use roost_auth::{
    Approval, AuthContext, BuiltinRole, Creator, DenyCode, DeviceSpec, FleetSettings,
    GrantResolved, GrantSpec, Permit, Policy, PolicyChange, PolicyEntry, PolicyKind, PolicyObject,
    PolicySpec, Principal, Privilege, RoleSpec, Signed, SignerId, Target, TokenSpec, UserVia,
    check_policy_change, effective_on,
};
use roost_fleet_core::{
    Assurance, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, Origin, Roster, RosterOp,
};
use roost_service::{About as _, NamedPolicy, PolicyVerb, WriteOptions, policy_op};
use roost_types::{Generation, Labels, Manager, Name, ObjectId, UnixMillis, VmId};
use tokio::sync::MutexGuard;

use crate::{Access, grants::Meaning, internal, invalid, projects::Cleared};

pub fn unknown(kind: PolicyKind, name: &Name) -> Problem {
    Problem::new(ProblemCode::NotFound, format!("there is no {kind} {name}"))
}

fn named<S: Clone>(
    name: &Name,
    entry: &PolicyEntry<S>,
    spec: impl FnOnce(S) -> PolicySpec,
) -> NamedPolicy {
    NamedPolicy {
        name: name.clone(),
        entry: PolicyEntry {
            spec: spec(entry.spec.clone()),
            labels: entry.labels.clone(),
            managed_by: entry.managed_by.clone(),
            generation: entry.generation,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
            revoked: entry.revoked,
        },
        resolved: None,
        partial: false,
    }
}

fn builtin(role: BuiltinRole) -> Option<NamedPolicy> {
    let entry = PolicyEntry {
        spec: RoleSpec {
            description: "Comes with roost.".to_owned(),
            privileges: role.privileges(),
        },
        labels: Labels::default(),
        managed_by: None,
        generation: Generation(1),
        created_at: UnixMillis(0),
        updated_at: UnixMillis(0),
        revoked: false,
    };
    let name = role.to_string().parse().ok()?;
    Some(named(&name, &entry, PolicySpec::Role))
}

/// The settings of a fleet for which nobody has written any.
fn unwritten_settings() -> NamedPolicy {
    let entry = PolicyEntry {
        spec: FleetSettings::default(),
        labels: Labels::default(),
        managed_by: None,
        generation: Generation(0),
        created_at: UnixMillis(0),
        updated_at: UnixMillis(0),
        revoked: false,
    };
    named(&Name::fleet_settings(), &entry, PolicySpec::Settings)
}

/// By name, with the built-in roles first.
pub fn objects(policy: &Policy, kind: PolicyKind) -> Vec<NamedPolicy> {
    macro_rules! all {
        ($map:ident, $spec:expr) => {
            (policy.$map.iter())
                .map(|(name, entry)| named(name, entry, $spec))
                .collect()
        };
    }
    let mut objects: Vec<_> = match kind {
        PolicyKind::Project => all!(projects, PolicySpec::Project),
        PolicyKind::User => all!(users, PolicySpec::User),
        PolicyKind::Group => all!(groups, PolicySpec::Group),
        PolicyKind::Role => {
            let own: Vec<_> = all!(roles, PolicySpec::Role);
            let builtin = BuiltinRole::ALL.iter().copied().filter_map(builtin);
            builtin.chain(own).collect()
        }
        PolicyKind::Acl => all!(acl, PolicySpec::Acl),
        PolicyKind::Token => all!(tokens, PolicySpec::Token),
        PolicyKind::Device => all!(devices, PolicySpec::Device),
        PolicyKind::Grant => (policy.grants.iter())
            .map(|(name, grant)| {
                let resolved = grant.resolved.clone();
                let object = named(name, &grant.entry, |spec| PolicySpec::Grant {
                    spec: Box::new(spec),
                    resolved,
                });
                NamedPolicy {
                    resolved: Some(grant.resolved.clone()),
                    ..object
                }
            })
            .collect(),
        PolicyKind::Settings if policy.fleet_settings().is_none() => vec![unwritten_settings()],
        PolicyKind::Settings => all!(settings, PolicySpec::Settings),
    };
    for object in &mut objects {
        object.partial = policy.unknown_in(kind, &object.name).next().is_some();
    }
    objects
}

pub fn object(policy: &Policy, kind: PolicyKind, name: &Name) -> Option<NamedPolicy> {
    let mut objects = objects(policy, kind).into_iter();
    objects.find(|object| object.name == *name)
}

/// The key of a token or a device, as an authority or the owner has to approve it. `None` also if
/// its user or role does not exist.
fn key_of(
    policy: &Policy,
    name: &Name,
    spec: &PolicySpec,
    assurance: Assurance,
) -> Option<KeyGrant> {
    let name = name.clone();
    let user = |name| policy.unique(PolicyKind::User, name);
    let role = |name| policy.unique(PolicyKind::Role, name);
    match spec {
        PolicySpec::Token(TokenSpec {
            owner,
            public_key,
            expires_at,
            ..
        }) => Some(KeyGrant {
            name,
            key: *public_key,
            owner: KeyOwner::Token { user: user(owner)? },
            assurance,
            roles_ceiling: None,
            not_after: *expires_at,
        }),
        PolicySpec::Device(DeviceSpec {
            user: owner,
            public_key,
            roles_ceiling,
            expires_at,
        }) => Some(KeyGrant {
            name,
            key: *public_key,
            owner: KeyOwner::Device { user: user(owner)? },
            assurance,
            roles_ceiling: match roles_ceiling {
                Some(ceiling) => Some(role(ceiling)?),
                None => None,
            },
            not_after: *expires_at,
        }),
        _ => None,
    }
}

/// The beginning of a write. The policy stays as it is until this is dropped.
struct Start<'a> {
    _changing: MutexGuard<'a, ()>,
    roster: Arc<Roster>,
    meaning: Option<Meaning>,
}

/// Everything that a write says, before anybody decided about it.
struct Wanted {
    name: Name,
    labels: Labels,
    managed_by: Option<Manager>,
    spec: PolicySpec,
    /// The projects of the VMs that a grant binds.
    projects: BTreeMap<VmId, Name>,
    /// Why the write fails even for somebody who may do it.
    missing: Option<Problem>,
}

impl Wanted {
    fn is(&self, current: &NamedPolicy) -> bool {
        let same_spec = match (&self.spec, &current.entry.spec) {
            // Whoever repeats a grant does not become its author.
            (
                PolicySpec::Grant { spec, resolved },
                PolicySpec::Grant {
                    spec: old,
                    resolved: before,
                },
            ) => {
                let GrantResolved { bound, images, .. } = resolved;
                spec == old && (bound, images) == (&before.bound, &before.images)
            }
            (new, old) => new == old,
        };
        same_spec
            && self.labels == current.entry.labels
            && self.managed_by == current.entry.managed_by
    }

    /// Whether it has a key that the fleet does not know as this user's yet.
    fn needs_approval(&self, policy: &Policy) -> bool {
        let owner_stays = match &self.spec {
            PolicySpec::Token(new) => {
                (policy.tokens.get(&self.name)).is_some_and(|old| old.spec.owner == new.owner)
            }
            PolicySpec::Device(new) => {
                (policy.devices.get(&self.name)).is_some_and(|old| old.spec.user == new.user)
            }
            _ => return false,
        };
        !owner_stays || policy.introduces_key(&self.name, &self.spec)
    }

    fn object(&self) -> Result<PolicyObject, Problem> {
        let (name, labels) = (self.name.clone(), self.labels.clone());
        PolicyObject::new(name, labels, self.managed_by.clone(), &self.spec).map_err(internal)
    }
}

fn require(permit: &Permit, kind: PolicyKind, verb: PolicyVerb) -> Result<(), Problem> {
    let op = policy_op(kind, verb);
    let op = op.ok_or_else(|| internal(format!("nobody can do this to a {kind}")))?;
    Ok(permit.require(op.id)?)
}

/// The same change for a key of the writer's own user that ends together with the one that he uses.
fn ending_as_well(policy: &Policy, by: &Principal, change: &PolicyChange) -> Option<PolicyChange> {
    let (who, end) = match by {
        Principal::User { user, via } => match via {
            UserVia::Device(id) => (user, policy.device(id)?.1.spec.expires_at?),
            UserVia::LocalSocket { .. } => return None,
        },
        Principal::Token { id, owner, .. } => (owner, policy.token(id)?.1.spec.expires_at?),
        _ => return None,
    };
    let mut change = change.clone();
    let PolicyChange::Put { object, .. } = &mut change else {
        return None;
    };
    let mut spec = object.spec().ok()?;
    match &mut spec {
        PolicySpec::Token(token) if token.owner == *who => token.expires_at = Some(end),
        PolicySpec::Device(device) if device.user == *who => device.expires_at = Some(end),
        _ => return None,
    }
    let (name, labels) = (object.name.clone(), object.labels.clone());
    **object = PolicyObject::new(name, labels, object.managed_by.clone(), &spec).ok()?;
    Some(change)
}

/// How a change that gives too much can still be made.
fn way_out(cx: &AuthContext<'_>, by: &Principal, change: &PolicyChange) -> &'static str {
    let ending = ending_as_well(cx.policy, by, change);
    if ending.is_some_and(|change| check_policy_change(cx, by, &change).is_ok()) {
        return "the key that you use ends, so give this one an end that is no later";
    }
    let mut signed = change.clone();
    if let PolicyChange::Put {
        approval: approval @ Approval::Missing,
        ..
    } = &mut signed
    {
        *approval = Approval::Given;
        if check_policy_change(cx, by, &signed).is_ok() {
            return "let an authority or another device of the user approve the key";
        }
    }
    "somebody who has this right there can do it, such as an administrator"
}

/// Who answers for what the holders of a grant do.
fn author(roster: &Roster, by: &Principal) -> Result<Creator, Problem> {
    by.creator(roster.policy()).ok_or_else(|| {
        let detail = "nobody would answer for the grant";
        Problem::new(ProblemCode::Forbidden, detail)
    })
}

fn asks(permit: &Permit) -> Result<&Principal, Problem> {
    let who = permit.principal();
    who.ok_or_else(|| internal("nobody asks for this change"))
}

impl Access {
    fn context<'a>(&self, roster: &'a Roster) -> AuthContext<'a> {
        roster.auth(self.deps.node.id, self.deps.clock.now())
    }

    pub fn read(&self, permit: &Permit) -> Result<NamedPolicy, Problem> {
        let (kind, name) = permit.policy()?;
        require(permit, kind, PolicyVerb::Get)?;
        object(self.roster()?.policy(), kind, name).ok_or_else(|| unknown(kind, name))
    }

    /// Refuses what the policy cannot hold, and what `by` may not hand out or take away.
    fn check(
        &self,
        roster: &Roster,
        by: &Principal,
        change: &PolicyChange,
        problem: Result<(), String>,
    ) -> Result<(), Problem> {
        let context = self.context(roster);
        let Err(denied) = check_policy_change(&context, by, change) else {
            return Ok(());
        };
        let everything = Target::access(None);
        if effective_on(&context, by, &everything).contains(&Privilege::AccessRead) {
            problem.map_err(invalid)?;
            let gives_too_much = denied.code == DenyCode::Escalation;
            let refused = Problem::from(denied);
            return Err(if gives_too_much {
                refused.with_hint(way_out(&context, by, change))
            } else {
                refused
            });
        }
        // Which of the two it is would tell what exists, and the reason names it.
        let detail = "it refers to something that does not exist, or gives or takes rights that you may \
                      not hand out";
        Err(Problem::new(ProblemCode::Forbidden, detail))
    }

    pub async fn submit(
        &self,
        permit: &Permit,
        op: RosterOp,
        options: &WriteOptions,
    ) -> Result<(), Problem> {
        let origin = match &options.proof {
            Some(proof) => Origin::Request(proof.to_token().into_bytes()),
            None => Origin::local(self.deps.node.id, asks(permit)?).map_err(internal)?,
        };
        let fleet = self.deps.late.fleet()?;
        fleet.submit(permit, op, origin).await.map(drop)
    }

    /// Waits until nobody else changes the policy. Finding out what a grant means may take other
    /// nodes, and nobody who wants to revoke a key waits for them, so it comes before.
    async fn start(
        &self,
        by: &Principal,
        name: &Name,
        grant: Option<&GrantSpec>,
    ) -> Result<Start<'_>, Problem> {
        const ATTEMPTS: u32 = 5;
        for _ in 0..ATTEMPTS {
            let seen = self.roster()?;
            let meaning = match grant {
                Some(spec) => {
                    let before = seen.policy().grants.get(name);
                    Some(self.resolve(&seen, by, spec, before).await?)
                }
                None => None,
            };
            let changing = self.changing.lock().await;
            let roster = self.roster()?;
            if meaning.is_none() || roster.head() == seen.head() {
                return Ok(Start {
                    _changing: changing,
                    roster,
                    meaning,
                });
            }
        }
        let detail = "the policy changed whenever the VMs of the grant were found";
        Err(Problem::new(ProblemCode::Conflict, detail))
    }

    pub async fn write(
        &self,
        permit: &Permit,
        labels: Labels,
        spec: PolicySpec,
        binding: Option<Signed<KeyBinding>>,
        options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        let (kind, name) = permit.policy()?;
        require(permit, kind, PolicyVerb::Put)?;
        if spec.kind() != kind {
            return Err(internal("the permit is for another kind of object"));
        }
        let by = asks(permit)?;
        let grant = match &spec {
            PolicySpec::Grant { spec, .. } if !options.release => Some(&**spec),
            _ => None,
        };
        let Start {
            _changing,
            roster,
            meaning,
        } = self.start(by, name, grant).await?;
        let current = object(roster.policy(), kind, name);
        let version = current.as_ref().map(NamedPolicy::version);
        options.check_version(version.as_deref())?;
        let managed_by = current
            .as_ref()
            .map(|known| known.entry.managed_by.as_ref());
        let managed_by = options.manager_after(managed_by)?;
        let mut wanted = Wanted {
            name: name.clone(),
            labels,
            managed_by,
            spec,
            projects: BTreeMap::new(),
            missing: None,
        };
        if let (true, Some(current)) = (options.release, &current) {
            wanted.labels = current.entry.labels.clone();
            wanted.spec = current.entry.spec.clone();
        } else if let (PolicySpec::Grant { resolved, .. }, Some(meaning)) =
            (&mut wanted.spec, meaning)
        {
            *resolved = GrantResolved {
                creator: author(&roster, by)?,
                bound: meaning.bound,
                images: meaning.images,
            };
            (wanted.projects, wanted.missing) = (meaning.projects, meaning.missing);
        }
        if let Some(current) = current.filter(|current| wanted.is(current)) {
            return Ok(Applied {
                object: current,
                changed: false,
            });
        }
        let object = wanted.object()?;
        let change = PolicyChange::Put {
            object: Box::new(object.clone()),
            projects: wanted.projects.clone(),
            approval: match &binding {
                _ if !wanted.needs_approval(roster.policy()) => Approval::NotNeeded,
                // Whether it holds is checked with the key, before anything is written.
                Some(_) => Approval::Given,
                None => Approval::Missing,
            },
        };
        let problem = roster.policy().check(name, &wanted.spec, roster.facts());
        let problem = problem.map_err(|error| error.to_string());
        self.check(&roster, by, &change, problem)?;
        if let Some(missing) = wanted.missing {
            return Err(missing);
        }
        let key = self.new_key(&roster, &wanted, binding)?;
        if options.dry_run {
            let mut policy = roster.policy().clone();
            policy.put(&object, wanted.spec, ObjectId::DRAFT, self.deps.clock.now());
            return after(&policy, kind, name);
        }
        if let Some(op) = key {
            self.submit(permit, op, &options).await?;
        }
        let roster = self.roster()?;
        if !(self::object(roster.policy(), kind, name)).is_some_and(|added| wanted.is(&added)) {
            let op = RosterOp::PutPolicy(Box::new(object));
            self.submit(permit, op, &options).await?;
        }
        after(self.roster()?.policy(), kind, name)
    }

    /// The operation that admits the key of a token or a device, if it needs one.
    fn new_key(
        &self,
        roster: &Roster,
        wanted: &Wanted,
        binding: Option<Signed<KeyBinding>>,
    ) -> Result<Option<RosterOp>, Problem> {
        if !wanted.needs_approval(roster.policy()) {
            return Ok(None);
        }
        let approved = match &binding {
            Some(binding) => binding.peek_unverified()?.grant.assurance,
            None => Assurance::Software,
        };
        let key = key_of(roster.policy(), &wanted.name, &wanted.spec, approved);
        let key = key.ok_or_else(|| internal("the key is of nobody"))?;
        let home = roster.node(&roster.home()).map(|home| home.sign_key);
        let evidence = match binding {
            Some(binding) => KeyEvidence::Binding(binding),
            None if home.is_some_and(|home| roster.authorities().contains_key(&home)) => {
                KeyEvidence::HomeAuthority
            }
            None => {
                let detail = "an authority or a device of the same user has to approve the key";
                return Err(invalid(detail).with_hint("binding"));
            }
        };
        let op = RosterOp::AddKey { key, evidence };
        let checked = roster.check(&op, self.deps.clock.now());
        checked.map_err(|error| match error {
            roost_fleet_core::RosterError::Exists(_) => {
                Problem::new(ProblemCode::AlreadyExists, error.to_string())
            }
            _ => invalid(error.to_string()),
        })?;
        Ok(Some(op))
    }

    pub async fn remove(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        let (kind, name) = permit.policy()?;
        require(permit, kind, PolicyVerb::Delete)?;
        if kind != PolicyKind::Project {
            return self.remove_now(permit, &options, None).await;
        }
        // Two that delete the same project would open it for each other. This takes other nodes,
        // for which nobody who wants to revoke a key has to wait.
        let _clearing = self.clearing.lock().await;
        self.removal(permit, &options)?;
        let cleared = self.clear_project(name, options.dry_run).await?;
        let removed = self.remove_now(permit, &options, Some(&cleared)).await;
        // The change may be in the roster although something failed after that.
        self.keep_project(&cleared).await?;
        removed
    }

    async fn remove_now(
        &self,
        permit: &Permit,
        options: &WriteOptions,
        cleared: Option<&Cleared>,
    ) -> Result<(), Problem> {
        let _changing = self.changing.lock().await;
        let removal = self.removal(permit, options)?;
        if let Some(cleared) = cleared {
            cleared.check(&*self.roster()?, self.deps.clock.now())?;
        }
        match removal {
            Some(op) if !options.dry_run => self.submit(permit, op, options).await,
            _ => Ok(()),
        }
    }

    /// What removes the object, unless that has happened. Fails if it has to stay.
    fn removal(
        &self,
        permit: &Permit,
        options: &WriteOptions,
    ) -> Result<Option<RosterOp>, Problem> {
        let (kind, name) = permit.policy()?;
        let roster = self.roster()?;
        let current = object(roster.policy(), kind, name);
        let current = current.ok_or_else(|| unknown(kind, name))?;
        options.check_version(Some(&current.version()))?;
        // Whoever deletes an object need not take it over first.
        let deletes = WriteOptions {
            adopt: true,
            ..options.clone()
        };
        deletes.manager_after(Some(current.entry.managed_by.as_ref()))?;
        let op = match &current.entry.spec {
            _ if current.entry.revoked => return Ok(None),
            PolicySpec::Token(token) => RosterOp::RevokeKey {
                id: SignerId::Token(token.id()),
            },
            PolicySpec::Device(device) => RosterOp::RevokeKey {
                id: SignerId::Device(device.id()),
            },
            _ => RosterOp::DeletePolicy {
                kind,
                name: name.clone(),
            },
        };
        self.check_removal(&roster, asks(permit)?, kind, name)?;
        Ok(Some(op))
    }

    fn check_removal(
        &self,
        roster: &Roster,
        by: &Principal,
        kind: PolicyKind,
        name: &Name,
    ) -> Result<(), Problem> {
        let change = PolicyChange::Delete {
            kind,
            name: name.clone(),
        };
        let problem = roster.policy().check_delete(kind, name);
        let problem = problem.map_err(|error| error.to_string());
        self.check(roster, by, &change, problem)
    }

    pub async fn revoke(
        &self,
        permit: &Permit,
        RevokeQuery { dry_run, unused }: RevokeQuery,
    ) -> Result<Applied<RevokedKey>, Problem> {
        permit.require(ops::KEY_REVOKE.spec.id)?;
        let key = permit.key()?;
        let _changing = self.changing.lock().await;
        let roster = self.roster()?;
        let policy = roster.policy();
        let known = match &key {
            SignerId::Token(id) => {
                (policy.token(id)).map(|(name, token)| (PolicyKind::Token, name, token.revoked))
            }
            SignerId::Device(id) => {
                let device = policy.device(id);
                device.map(|(name, device)| (PolicyKind::Device, name, device.revoked))
            }
            SignerId::Node(_) => {
                return Err(invalid("remove the node instead of its key"));
            }
        };
        let revoked =
            match known {
                Some((kind, name, revoked)) => {
                    if !revoked {
                        self.check_removal(&roster, asks(permit)?, kind, name)?;
                    }
                    revoked
                }
                None => {
                    let revoked = roster.is_revoked(&key) == Some(true);
                    if !revoked && !unused {
                        let detail = "the fleet does not know this key";
                        return Err(Problem::new(ProblemCode::NotFound, detail).with_hint(format!(
                        "to take back an approval that nobody has used yet, run `roost fleet \
                         revoke {key} --unused`"
                    )));
                    }
                    revoked
                }
            };
        if !revoked && !dry_run {
            let op = RosterOp::RevokeKey { id: key };
            self.submit(permit, op, &WriteOptions::default()).await?;
        }
        Ok(Applied {
            object: RevokedKey { key },
            changed: !revoked,
        })
    }
}

fn after(policy: &Policy, kind: PolicyKind, name: &Name) -> Result<Applied<NamedPolicy>, Problem> {
    let object = object(policy, kind, name);
    let object = object.ok_or_else(|| internal("the change is not in the roster"))?;
    Ok(Applied {
        object,
        changed: true,
    })
}

#[cfg(test)]
mod tests {
    use roost_auth::{
        GroupSpec, ProjectSpec, ScopePath, Signer as _, Subject, TokenRole, UserSpec,
    };
    use roost_service::{AccessService as _, testing::key};
    use roost_types::{Millis, TokenId};

    use super::*;
    use crate::testing::{Setup, acl, name, on_device, setup, user, user_with_account};

    fn role(privileges: &[Privilege]) -> PolicySpec {
        PolicySpec::Role(RoleSpec {
            description: String::new(),
            privileges: privileges.iter().copied().collect(),
        })
    }

    fn token(owner: &str, n: u8, role: &str) -> PolicySpec {
        PolicySpec::Token(TokenSpec {
            owner: name(owner),
            public_key: key(n).public(),
            roles: vec![TokenRole {
                path: "/".parse().unwrap(),
                role: name(role),
                propagate: true,
            }],
            expires_at: None,
        })
    }

    fn device_spec(grant: &KeyGrant) -> PolicySpec {
        PolicySpec::Device(DeviceSpec {
            user: grant.owner.user().name.clone(),
            public_key: grant.key,
            roles_ceiling: None,
            expires_at: None,
        })
    }

    fn project(description: &str) -> PolicySpec {
        PolicySpec::Project(ProjectSpec {
            description: description.to_owned(),
            ..ProjectSpec::default()
        })
    }

    fn members(of: &[&str]) -> PolicySpec {
        PolicySpec::Group(GroupSpec {
            members: of.iter().map(|member| name(member)).collect(),
        })
    }

    fn code<T: std::fmt::Debug>(result: Result<T, Problem>) -> ProblemCode {
        result.unwrap_err().code
    }

    fn options() -> WriteOptions {
        WriteOptions::default()
    }

    /// The version that everything in the setup has.
    fn head(setup: &Setup) -> u64 {
        setup.roster().head().1
    }

    #[tokio::test]
    async fn an_object_is_written_once_and_read_as_it_was_written() {
        let setup = setup().await;
        let root = setup.root();
        setup
            .put(
                &root,
                "alice",
                PolicySpec::User(UserSpec::default()),
                options(),
            )
            .await
            .unwrap();
        for (called, spec) in [
            ("lab", project("a")),
            ("alice", user_with_account("home", 1001)),
            ("staff", members(&["alice"])),
            ("starter", role(&[Privilege::VmPower])),
            (
                "alice-starts",
                acl("/projects/lab", user("alice"), "starter"),
            ),
        ] {
            let kind = spec.kind();
            let put = || setup.put(&root, called, spec.clone(), options());
            let applied = put().await.unwrap();
            assert!(applied.changed, "{kind}");
            assert_eq!(applied.object.entry.spec, spec);
            let before = head(&setup);
            assert!(!put().await.unwrap().changed, "{kind}");
            assert_eq!(head(&setup), before);

            let permit = setup.permit(&root, PolicyVerb::Get, kind, called).await;
            let read = setup.access.get(&permit.unwrap()).await.unwrap();
            assert_eq!(read, applied.object);
            let listed = setup.access.list(&root, kind).await.unwrap();
            assert!(listed.contains(&read), "{kind}");
        }
        for (kind, called) in [
            (PolicyKind::Acl, "alice-starts"),
            (PolicyKind::Role, "starter"),
            (PolicyKind::Group, "staff"),
            (PolicyKind::User, "alice"),
            (PolicyKind::Project, "lab"),
        ] {
            setup.delete(&root, kind, called).await.unwrap();
            let again = setup.delete(&root, kind, called).await;
            assert_eq!(code(again), ProblemCode::NotFound, "{kind}");
        }
    }

    #[test]
    fn an_object_that_is_known_only_in_part_says_so() {
        let mut policy = Policy::default();
        for (called, spec) in [("ops", r#"{"until":9}"#), ("staff", "{}")] {
            let newer = PolicyObject {
                kind: PolicyKind::Group,
                name: name(called),
                labels: Labels::default(),
                managed_by: None,
                spec_json: spec.into(),
                resolved_json: Vec::new(),
            };
            policy.put_read(&newer, newer.read(), ObjectId::DRAFT, UnixMillis(1));
        }
        let partial = |called| {
            let group = object(&policy, PolicyKind::Group, &name(called));
            group.unwrap().partial
        };
        assert!(partial("ops") && !partial("staff"));
    }

    #[tokio::test]
    async fn a_dry_run_and_a_stale_version_change_nothing() {
        let setup = setup().await;
        let root = setup.root();
        let first = setup.put(&root, "lab", project("a"), options()).await;
        let first = first.unwrap().object;
        let before = head(&setup);
        let dry = WriteOptions {
            dry_run: true,
            ..options()
        };
        let applied = setup.put(&root, "lab", project("b"), dry.clone()).await;
        let applied = applied.unwrap();
        assert!(applied.changed);
        assert_eq!(applied.object.entry.spec, project("b"));
        // A dry run finds the same mistakes.
        let nobody = acl("/", user("nobody"), "viewer");
        let refused = setup.put(&root, "x", nobody, dry).await;
        assert_eq!(code(refused), ProblemCode::Unprocessable);
        assert_eq!(head(&setup), before);

        let expects = |version: &str| WriteOptions {
            if_match: Some(version.to_owned()),
            ..options()
        };
        let put = |version| setup.put(&root, "lab", project("c"), expects(version));
        assert_eq!(code(put("1-1").await), ProblemCode::PreconditionFailed);
        assert!(put(&first.version()).await.unwrap().changed);
        // The version that it had before.
        let again = setup.put(&root, "lab", project("d"), expects(&first.version()));
        assert_eq!(code(again.await), ProblemCode::PreconditionFailed);
        let new = setup.put(&root, "new", project("d"), expects("1-1"));
        assert_eq!(code(new.await), ProblemCode::PreconditionFailed);
    }

    #[tokio::test]
    async fn a_managed_object_belongs_to_its_manager() {
        let setup = setup().await;
        let root = setup.root();
        let by = |manager: &str, force| WriteOptions {
            manager: Some(name(manager).into()),
            force,
            ..options()
        };
        let put = |text: &str, options| setup.put(&root, "lab", project(text), options);
        let before = setup.permit(&root, PolicyVerb::Put, PolicyKind::Project, "lab");
        let before = before.await.unwrap();
        let applied = put("a", by("nix", false)).await.unwrap();
        assert_eq!(applied.object.entry.managed_by, Some(name("nix").into()));
        for refused in [options(), by("tofu", false)] {
            let refused = put("b", refused).await;
            assert_eq!(code(refused), ProblemCode::ManagedByOther);
        }
        let refused = setup.delete(&root, PolicyKind::Project, "lab").await;
        assert_eq!(code(refused), ProblemCode::ManagedByOther);
        // Whoever asked before it had a manager was not asked whether he may override one.
        let (labels, late) = (Labels::default(), by("tofu", true));
        let late = setup.access.put(&before, labels, project("b"), None, late);
        assert_eq!(code(late.await), ProblemCode::ManagedByOther);
        let applied = put("b", by("tofu", true)).await.unwrap();
        assert_eq!(applied.object.entry.managed_by, Some(name("tofu").into()));
        // A release leaves everything else as it is.
        let release = WriteOptions {
            release: true,
            ..by("tofu", false)
        };
        let released = put("ignored", release).await.unwrap().object;
        assert_eq!(released.entry.managed_by, None);
        assert_eq!(released.entry.spec, project("b"));
        setup
            .delete(&root, PolicyKind::Project, "lab")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn builtin_roles_are_shown_and_stay_as_they_are() {
        let setup = setup().await;
        let root = setup.root();
        let roles = setup.access.list(&root, PolicyKind::Role).await.unwrap();
        assert_eq!(roles.len(), BuiltinRole::ALL.len());
        let permit = setup.permit(&root, PolicyVerb::Get, PolicyKind::Role, "admin");
        let admin = setup.access.get(&permit.await.unwrap()).await.unwrap();
        assert!(roles.contains(&admin));
        let changed = setup.put(&root, "viewer", role(&[Privilege::VmDelete]), options());
        assert_eq!(code(changed.await), ProblemCode::Unprocessable);
        let deleted = setup.delete(&root, PolicyKind::Role, "admin").await;
        assert_eq!(code(deleted), ProblemCode::Unprocessable);
    }

    /// Mallory may change the whole policy, and can start VMs. That is all she may hand out.
    #[tokio::test]
    async fn nobody_hands_out_what_they_do_not_have() {
        let setup = setup().await;
        setup.add_user("alice", 20, "/", "admin");
        setup.fleet.put(
            "clerk",
            &role(&[
                Privilege::AccessRead,
                Privilege::AccessModify,
                Privilege::KeyRead,
                Privilege::KeyManage,
                Privilege::GrantRead,
                Privilege::GrantModify,
                Privilege::ProjectRead,
                Privilege::ProjectModify,
                Privilege::VmPower,
            ]),
        );
        let mallory = setup.add_user("mallory", 21, "/", "clerk");
        setup.fleet.put("lab", &project(""));
        setup.fleet.put("admins", &members(&["alice"]));
        let everything = acl("/", Subject::Group(name("admins")), "admin");
        setup.fleet.put("admins", &everything);
        let before = head(&setup);

        let grant = GrantSpec {
            privileges: [Privilege::VmExec].into(),
            ..serde_json::from_value(serde_json::json!({ "project": "lab" })).unwrap()
        };
        let grant = PolicySpec::Grant {
            spec: Box::new(grant),
            resolved: GrantResolved {
                creator: Creator::User(setup.fleet.unique(PolicyKind::User, "alice")),
                bound: BTreeMap::new(),
                images: BTreeMap::new(),
            },
        };
        for (how, called, spec) in [
            ("an ACL entry", "x", acl("/", user("mallory"), "admin")),
            (
                "an ACL entry of somebody else",
                "alice-admin",
                acl("/", user("mallory"), "admin"),
            ),
            ("a group", "admins", members(&["alice", "mallory"])),
            (
                "a role",
                "clerk",
                role(&[Privilege::AccessModify, Privilege::VmExec]),
            ),
            ("an account", "alice", user_with_account("home", 1001)),
            (
                "a token of an administrator",
                "t",
                token("alice", 30, "admin"),
            ),
            ("a grant", "g", grant),
        ] {
            let refused = setup.put(&mallory, called, spec, options()).await;
            let refused = refused.map(drop).unwrap_err();
            assert_eq!(
                refused.code,
                ProblemCode::Forbidden,
                "{how}: {}",
                refused.detail
            );
        }
        let device = setup.fleet.device("alice", "mine", 31);
        let permit = setup.permit(&mallory, PolicyVerb::Put, PolicyKind::Device, "mine");
        let permit = permit.await.unwrap();
        let approved = Some(setup.fleet.approve(&device));
        let put = setup.access.put(
            &permit,
            Labels::default(),
            device_spec(&device),
            approved,
            options(),
        );
        assert_eq!(code(put.await), ProblemCode::Forbidden);
        assert_eq!(head(&setup), before);

        // What she has, she may give.
        setup.fleet.put("starter", &role(&[Privilege::VmPower]));
        let entry = acl("/projects/lab", user("mallory"), "starter");
        setup.put(&mallory, "x", entry, options()).await.unwrap();
    }

    #[tokio::test]
    async fn a_refusal_says_who_would_get_a_right_and_who_can_give_it() {
        let setup = setup().await;
        setup.fleet.trust_home();
        setup.add_user("alice", 20, "/", "admin");
        let rights = [
            Privilege::AccessRead,
            Privilege::AccessModify,
            Privilege::KeyRead,
            Privilege::KeyManage,
        ];
        setup.fleet.put("helper", &role(&rights));
        let helper = setup.add_user("helper", 21, "/access", "helper");
        let disabled = UserSpec {
            disabled: true,
            ..UserSpec::default()
        };
        setup.fleet.put("carol", &PolicySpec::User(disabled));
        setup.fleet.put("crew", &members(&[]));
        let phone = setup.fleet.device("carol", "phone", 31);
        let root = setup.root();
        for (called, spec, to) in [
            (
                "carol",
                acl("/", user("carol"), "viewer"),
                "the user carol, who is disabled now",
            ),
            (
                "crew",
                acl("/", Subject::Group(name("crew")), "viewer"),
                "whoever joins the group crew",
            ),
            (
                "starter",
                role(&[Privilege::VmPower]),
                "whoever is given the role starter there",
            ),
            (
                "dave",
                user_with_account("home", 1001),
                "the account 1001 on home, now or later",
            ),
            ("phone", device_spec(&phone), "of carol, now or later"),
        ] {
            let refused = setup.put(&helper, called, spec.clone(), options()).await;
            let refused = refused.map(drop).unwrap_err();
            assert_eq!(refused.code, ProblemCode::Forbidden, "{called}");
            assert!(refused.detail.contains(to), "{}", refused.detail);
            let hint = refused.hint.unwrap();
            let who = if called == "phone" {
                "approve the key"
            } else {
                "an administrator"
            };
            assert!(hint.contains(who), "{called}: {hint}");
            if called != "phone" {
                setup.put(&root, called, spec, options()).await.unwrap();
            }
        }
        let permit = setup.permit(&helper, PolicyVerb::Put, PolicyKind::Device, "phone");
        let permit = permit.await.unwrap();
        let approved = Some(setup.fleet.approve(&phone));
        let (labels, phone) = (Labels::default(), device_spec(&phone));
        let put = (setup.access).put(&permit, labels, phone, approved, options());
        assert!(put.await.unwrap().changed);
    }

    #[tokio::test]
    async fn a_key_that_ends_makes_none_that_lasts_longer() {
        // Nobody asks for an approval of a key that the fleet knows.
        let setup = setup().await;
        let rights = [
            Privilege::AccessRead,
            Privilege::KeyRead,
            Privilege::KeyManage,
        ];
        setup.fleet.put("keys", &role(&rights));
        let soon = setup.access.deps.clock.now().after(Millis(3_600_000));
        for user in ["alice", "bob"] {
            setup
                .fleet
                .put(user, &PolicySpec::User(UserSpec::default()));
        }
        setup.fleet.put("alice", &acl("/", user("alice"), "admin"));
        setup.fleet.put("bob", &acl("/", user("bob"), "keys"));
        let tablet = KeyGrant {
            not_after: Some(soon),
            ..setup.fleet.device("alice", "tablet", 31)
        };
        setup.fleet.add_key(tablet);
        let ci = KeyGrant {
            not_after: Some(soon),
            ..setup.fleet.token("bob", "ci", 32)
        };
        setup.fleet.add_key(ci);
        let device = |expires_at| {
            PolicySpec::Device(DeviceSpec {
                user: name("alice"),
                public_key: key(31).public(),
                roles_ceiling: None,
                expires_at,
            })
        };
        let token = |expires_at| {
            PolicySpec::Token(TokenSpec {
                owner: name("bob"),
                public_key: key(32).public(),
                roles: vec![TokenRole {
                    path: ScopePath::Root,
                    role: name("keys"),
                    propagate: true,
                }],
                expires_at,
            })
        };
        setup.fleet.put("ci", &token(Some(soon)));
        let on_token = Principal::Token {
            id: TokenId::from_digest(&key(32).public().digest()),
            name: name("ci"),
            owner: name("bob"),
        };
        let kinds: [(_, _, &dyn Fn(_) -> PolicySpec); 2] = [
            (on_device("alice", 31), "tablet", &device),
            (on_token, "ci", &token),
        ];
        for (by, called, spec) in kinds {
            for end in [None, Some(soon.after(Millis(1)))] {
                let longer = setup.put(&by, called, spec(end), options()).await;
                let refused = longer.map(drop).unwrap_err();
                assert_eq!(refused.code, ProblemCode::Forbidden, "{called}");
                let hint = refused.hint.unwrap();
                assert!(hint.contains("give this one an end"), "{called}: {hint}");
                assert!(
                    refused.detail.ends_with("ends sooner"),
                    "{}",
                    refused.detail
                );
            }
            let as_long = setup.put(&by, called, spec(Some(soon)), options()).await;
            assert!(!as_long.unwrap().changed, "{called}");
        }
        let root = setup.root();
        let longer = setup.put(&root, "tablet", device(None), options());
        assert!(longer.await.unwrap().changed);
    }

    #[tokio::test]
    async fn who_uses_a_key_that_ends_hears_what_a_new_one_needs() {
        let setup = setup().await;
        setup.fleet.trust_home();
        setup.add_user("alice", 20, "/", "admin");
        let rights = [
            Privilege::AccessRead,
            Privilege::KeyRead,
            Privilege::KeyManage,
        ];
        setup.fleet.put("keys", &role(&rights));
        setup
            .fleet
            .put("carol", &PolicySpec::User(UserSpec::default()));
        setup
            .fleet
            .put("eve", &PolicySpec::User(UserSpec::default()));
        setup.fleet.put("carol", &acl("/", user("carol"), "keys"));
        let soon = setup.access.deps.clock.now().after(Millis(3_600_000));
        let laptop = KeyGrant {
            not_after: Some(soon),
            ..setup.fleet.device("carol", "laptop", 23)
        };
        setup.fleet.add_key(laptop);
        let carol = on_device("carol", 23);
        let phone = |of: &str, expires_at| {
            PolicySpec::Device(DeviceSpec {
                user: name(of),
                public_key: key(24).public(),
                roles_ceiling: None,
                expires_at,
            })
        };
        for (of, says) in [("carol", "no later"), ("eve", "approve the key")] {
            let refused = setup.put(&carol, "phone", phone(of, None), options()).await;
            let hint = refused.map(drop).unwrap_err().hint.unwrap();
            assert!(hint.contains(says), "{of}: {hint}");
        }
        let done = setup.put(&carol, "phone", phone("carol", Some(soon)), options());
        assert!(done.await.unwrap().changed);
        // An earlier end than now is no way to give somebody else a later one.
        let tablet = KeyGrant {
            not_after: Some(soon.after(Millis(3_600_000))),
            ..setup.fleet.device("eve", "tablet", 25)
        };
        let forever = device_spec(&tablet);
        setup.fleet.add_key(tablet);
        let refused = setup.put(&carol, "tablet", forever, options()).await;
        let hint = refused.map(drop).unwrap_err().hint.unwrap();
        assert!(hint.contains("an administrator"), "{hint}");
    }

    #[tokio::test]
    async fn an_approval_counts_only_where_it_is_checked() {
        let setup = setup().await;
        setup.fleet.trust_home();
        setup.add_user("alice", 20, "/", "admin");
        // What she already may do would need no approval to be refused.
        setup
            .fleet
            .put("carol", &PolicySpec::User(UserSpec::default()));
        let keys = [Privilege::KeyRead, Privilege::KeyManage];
        setup.fleet.put("porter", &role(&keys));
        let porter = setup.add_user("porter", 21, "/", "porter");
        let limited = |n, ceiling: Option<&str>| {
            PolicySpec::Device(DeviceSpec {
                user: name("carol"),
                public_key: key(n).public(),
                roles_ceiling: ceiling.map(name),
                expires_at: None,
            })
        };
        let known = limited(31, Some("viewer"));
        (setup.put(&setup.root(), "phone", known, options()).await).unwrap();
        let before = head(&setup);
        // The fleet knows the key of the phone, so it asks for no approval and looks at none.
        for (called, n) in [("phone", 31), ("tablet", 32)] {
            let binding = KeyBinding {
                fleet: setup.roster().fleet_id(),
                grant: setup.fleet.device("carol", called, n),
                after: Generation(0),
                not_after: None,
            };
            let forged = Signed::sign(&binding, &key(99)).unwrap();
            for dry_run in [false, true] {
                let options = WriteOptions {
                    dry_run,
                    ..options()
                };
                let permit = setup.permit(&porter, PolicyVerb::Put, PolicyKind::Device, called);
                let permit = permit.await.unwrap();
                let (labels, approval) = (Labels::default(), Some(forged.clone()));
                let put = (setup.access).put(&permit, labels, limited(n, None), approval, options);
                put.await.map(drop).unwrap_err();
            }
        }
        assert_eq!(head(&setup), before);
    }

    #[tokio::test]
    async fn the_name_of_a_revoked_key_gives_nothing_to_the_next_one() {
        let setup = setup().await;
        setup.fleet.trust_home();
        setup.add_user("alice", 20, "/", "admin");
        (setup.fleet).add_key(setup.fleet.token("alice", "ci", 30));
        let keys = [Privilege::KeyRead, Privilege::KeyManage];
        setup.fleet.put("porter", &role(&keys));
        let porter = setup.add_user("porter", 21, "/", "porter");
        let root = setup.root();
        for (kind, called) in [
            (PolicyKind::Device, "alice-laptop"),
            (PolicyKind::Token, "ci"),
        ] {
            setup.delete(&root, kind, called).await.unwrap();
        }
        for (called, spec) in [
            (
                "alice-laptop",
                device_spec(&setup.fleet.device("alice", "alice-laptop", 31)),
            ),
            ("ci", token("alice", 32, "admin")),
        ] {
            let before = head(&setup);
            for dry_run in [false, true] {
                let options = WriteOptions {
                    dry_run,
                    ..options()
                };
                let refused = setup.put(&porter, called, spec.clone(), options).await;
                assert_eq!(code(refused), ProblemCode::Forbidden, "{called}");
            }
            assert_eq!(head(&setup), before);
            let applied = setup.put(&root, called, spec, options()).await.unwrap();
            assert!(!applied.object.entry.revoked);
        }
    }

    #[tokio::test]
    async fn the_last_administrator_stays() {
        let setup = setup().await;
        setup.add_user("alice", 20, "/", "admin");
        let root = setup.root();
        let disabled = PolicySpec::User(UserSpec {
            disabled: true,
            ..UserSpec::default()
        });
        for refused in [
            setup.delete(&root, PolicyKind::Acl, "alice-admin").await,
            setup.delete(&root, PolicyKind::User, "alice").await,
            (setup.put(&root, "alice", disabled, options()).await).map(drop),
        ] {
            assert_eq!(code(refused), ProblemCode::Forbidden);
        }
        // Root can approve another device, and nothing may delay that a lost one is locked out.
        let lost = setup.delete(&root, PolicyKind::Device, "alice-laptop");
        lost.await.unwrap();
        setup.add_user("bob", 21, "/", "admin");
        setup
            .delete(&root, PolicyKind::Acl, "alice-admin")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_mistake_is_explained_only_to_somebody_who_may_read_the_policy() {
        let setup = setup().await;
        setup.add_user("alice", 20, "/", "admin");
        let keys = [Privilege::KeyRead, Privilege::KeyManage];
        setup.fleet.put("porter", &role(&keys));
        let porter = setup.add_user("porter", 21, "/", "porter");
        let detail = |by: Principal, owner: &'static str| {
            let setup = &setup;
            async move {
                let put = setup.put(&by, "t", token(owner, 30, "viewer"), options());
                let problem = put.await.map(drop).unwrap_err();
                (problem.code, problem.detail)
            }
        };
        let (code, text) = detail(setup.root(), "nobody").await;
        assert_eq!(code, ProblemCode::Unprocessable);
        assert!(text.contains("nobody"), "{text}");
        let (code, text) = detail(porter, "nobody").await;
        assert_eq!(code, ProblemCode::Forbidden);
        assert!(!text.contains("there is no"), "{text}");
    }

    #[tokio::test]
    async fn a_key_needs_an_approval_and_stays_known_after_it_was_revoked() {
        let setup = setup().await;
        setup.add_user("alice", 20, "/", "admin");
        setup.add_user("bob", 21, "/", "admin");
        let root = setup.root();
        // The home of this fleet is not an authority, so it cannot approve a key itself.
        let spec = token("alice", 30, "viewer");
        let refused = setup.put(&root, "ci", spec.clone(), options()).await;
        assert_eq!(code(refused), ProblemCode::Unprocessable);

        let grant = key_of(
            setup.roster().policy(),
            &name("ci"),
            &spec,
            Assurance::Software,
        )
        .unwrap();
        let approved = Some(setup.fleet.approve(&grant));
        let labels =
            serde_json::from_value::<Labels>(serde_json::json!({ "for": "tests" })).unwrap();
        let permit = (setup
            .permit(&root, PolicyVerb::Put, PolicyKind::Token, "ci")
            .await)
            .unwrap();
        let mut other = spec.clone();
        if let PolicySpec::Token(token) = &mut other {
            token.public_key = key(31).public();
        }
        let put = |spec: &PolicySpec, options| {
            let (labels, spec) = (labels.clone(), spec.clone());
            (setup.access).put(&permit, labels, spec, approved.clone(), options)
        };
        let mistaken = put(&other, options()).await;
        assert_eq!(code(mistaken), ProblemCode::Unprocessable);
        let dry = WriteOptions {
            dry_run: true,
            ..options()
        };
        let before = head(&setup);
        assert_eq!(put(&spec, dry).await.unwrap().object.entry.spec, spec);
        assert_eq!(head(&setup), before);
        let added = put(&spec, options()).await.unwrap().object;
        assert_eq!((&added.entry.spec, &added.entry.labels), (&spec, &labels));

        let id = SignerId::Token(TokenId::from_digest(&key(30).public().digest()));
        let revoke = |dry_run| {
            let setup = &setup;
            async move {
                let target = setup.access.key_target(id).await.unwrap();
                let root = setup.root();
                let permit = setup.permit_for(&root, "key.revoke", Privilege::KeyManage, &target);
                let query = revoke_query(dry_run, false);
                let revoked = setup.access.revoke_key(&permit.unwrap(), query).await;
                let now = setup.roster().policy().tokens[&name("ci")].revoked;
                (revoked.unwrap().changed, now)
            }
        };
        assert_eq!(revoke(true).await, (true, false));
        assert_eq!(revoke(false).await, (true, true));
        assert_eq!(revoke(false).await, (false, true));
        // Deleting it says the same again, and writing it does not bring it back.
        setup.delete(&root, PolicyKind::Token, "ci").await.unwrap();
        let again = put(&spec, options()).await.unwrap();
        assert!(!again.changed && again.object.entry.revoked);
    }

    fn revoke_query(dry_run: bool, unused: bool) -> RevokeQuery {
        RevokeQuery { dry_run, unused }
    }

    #[tokio::test]
    async fn an_approval_can_be_taken_back_before_anybody_used_it() {
        let setup = setup().await;
        let root = setup.root();
        setup
            .fleet
            .put("bob", &PolicySpec::User(UserSpec::default()));
        let approved = setup.fleet.approve(&setup.fleet.token("bob", "ci", 30));
        let id = SignerId::Token(TokenId::from_digest(&key(30).public().digest()));
        let revoke = async |dry_run, unused| {
            let target = setup.access.key_target(id).await.unwrap();
            let permit = setup.permit_for(&root, "key.revoke", Privilege::KeyManage, &target);
            let query = revoke_query(dry_run, unused);
            let revoked = setup.access.revoke_key(&permit.unwrap(), query).await;
            revoked.map(|done| (done.changed, setup.roster().is_revoked(&id)))
        };
        // An id with a mistake in it must not look like a key that is gone.
        let refused = revoke(false, false).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::NotFound);
        assert_eq!(revoke(true, true).await.unwrap(), (true, None));
        assert_eq!(revoke(false, true).await.unwrap(), (true, Some(true)));
        for unused in [true, false] {
            assert_eq!(revoke(false, unused).await.unwrap(), (false, Some(true)));
        }

        let permit = setup.permit(&root, PolicyVerb::Put, PolicyKind::Token, "ci");
        let permit = permit.await.unwrap();
        let (labels, spec) = (Labels::default(), token("bob", 30, "viewer"));
        let put = setup
            .access
            .put(&permit, labels, spec, Some(approved), options());
        let refused = put.await.map(drop).unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unprocessable);
        assert!(refused.detail.contains("was revoked"), "{refused:?}");
    }

    #[tokio::test]
    async fn an_approval_is_not_for_the_next_user_of_that_name() {
        let setup = setup().await;
        let root = setup.root();
        let bob = PolicySpec::User(UserSpec::default());
        setup.fleet.put("bob", &bob);
        let approve = |setup: &Setup| setup.fleet.approve(&setup.fleet.token("bob", "ci", 30));
        let old = approve(&setup);
        setup.delete(&root, PolicyKind::User, "bob").await.unwrap();
        setup.fleet.put("bob", &bob);

        let put = async |binding| {
            let permit = setup.permit(&root, PolicyVerb::Put, PolicyKind::Token, "ci");
            let (permit, labels) = (permit.await.unwrap(), Labels::default());
            let spec = token("bob", 30, "viewer");
            (setup
                .access
                .put(&permit, labels, spec, Some(binding), options()))
            .await
        };
        let refused = put(old).await.map(drop).unwrap_err();
        assert_eq!(refused.code, ProblemCode::Unprocessable);
        assert!(refused.detail.contains("was deleted"), "{refused:?}");
        assert!(put(approve(&setup)).await.unwrap().changed);
    }

    #[tokio::test]
    async fn a_permit_is_for_one_operation() {
        let setup = setup().await;
        let root = setup.root();
        setup.fleet.put("lab", &project(""));
        let kind = PolicyKind::Project;
        let get = (setup.permit(&root, PolicyVerb::Get, kind, "lab").await).unwrap();
        let put = (setup.permit(&root, PolicyVerb::Put, kind, "lab").await).unwrap();
        assert!(setup.access.get(&put).await.is_err());
        assert!(setup.access.delete(&get, options()).await.is_err());
        assert!(
            setup
                .access
                .revoke_key(&get, revoke_query(false, false))
                .await
                .is_err()
        );
        let written = setup
            .access
            .put(&get, Labels::default(), project("x"), None, options());
        assert!(written.await.is_err());
        assert!(
            setup
                .access
                .audit_list(&get, Default::default())
                .await
                .is_err()
        );
        // Nor for another kind of object.
        let role = role(&[]);
        let written = setup
            .access
            .put(&put, Labels::default(), role, None, options());
        assert!(written.await.is_err());
    }
}
