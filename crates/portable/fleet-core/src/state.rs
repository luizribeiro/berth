use std::collections::{BTreeMap, BTreeSet};

use berth_auth::{
    CLOCK_SKEW, DeviceSpec, EVERYTHING, Nodes, Policy, PolicyError, PolicyKind, PolicyObject,
    PolicySpec, ProjectSpec, PublicKey, Signed, SignerId, TokenSpec, VerifyError, lenient::Read,
};
use berth_spec::drop_unusable;
use berth_types::{
    Blake3, Epoch, FleetId, Generation, InviteId, Labels, Name, NodeId, ObjectId, UniqueName,
    UnixMillis,
};

use crate::{
    Assurance, Change, Genesis, InviteGrant, InviteKind, KeyEvidence, KeyGrant, KeyOwner,
    NodeRecord, RelayRecord, Removed, RosterError, RosterOp, Tombstone, passive::PassiveEntry,
};

const DEFAULT_PROJECT: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authority {
    pub name: Name,
    pub assurance: Assurance,
}

/// What became of an invite. Invites are signed offline, so an open one is not known here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spent {
    By(SignerId),
    Revoked,
}

/// What a chain of changes adds up to. It depends on the chain alone, so nodes that have the same
/// chain agree on it, whatever else they have heard. One that runs an older version may know less
/// of it, and then allows less.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub fleet: FleetId,
    pub epoch: Epoch,
    pub seq: u64,
    pub head: Blake3,
    /// The latest time that any change of this home node names.
    pub latest: UnixMillis,
    /// Digest of the change that opened the epoch.
    pub opening: Blake3,
    pub home: NodeId,
    pub authorities: BTreeMap<PublicKey, Authority>,
    pub former_authorities: BTreeSet<PublicKey>,
    pub nodes: BTreeMap<NodeId, NodeRecord>,
    /// When each of them was removed.
    pub former_nodes: BTreeMap<NodeId, UnixMillis>,
    /// The part of `nodes` that authorization needs.
    pub facts: Nodes,
    pub relays: BTreeMap<Name, RelayRecord>,
    pub assurance: BTreeMap<SignerId, Assurance>,
    pub invites: BTreeMap<InviteId, Spent>,
    /// Revoked keys that the policy does not have: their name went to another key, or they were
    /// revoked before anybody added them. An approval must not bring them in.
    pub barred: BTreeSet<SignerId>,
    pub policy: Policy,
    /// By kind and name. A newer version may have made kinds that this one does not know.
    pub passive: BTreeMap<(Name, Name), PassiveEntry>,
}

/// Who signed a change, as far as the rules care. A home node can be an authority as well.
#[derive(Clone, Copy)]
struct Signer {
    authority: bool,
    home: bool,
}

/// Whether it is the object that has the name now, which the caller has made sure of.
fn is_named(what: Option<&UniqueName>, name: &Name) -> bool {
    what.is_some_and(|what| what.name == *name)
}

fn exists(what: &impl ToString) -> RosterError {
    RosterError::Exists(what.to_string())
}

fn unknown(what: &impl ToString) -> RosterError {
    RosterError::Unknown(what.to_string())
}

/// A signature that holds over something unreadable comes from a newer version of berth.
pub(crate) fn outdated(error: VerifyError) -> RosterError {
    match error {
        VerifyError::Undecodable => RosterError::Outdated,
        other => RosterError::Signature(other),
    }
}

impl State {
    pub fn genesis(signed: &Signed<Genesis>) -> Result<Self, RosterError> {
        let genesis = signed
            .verify(signed.claimed_key())
            .map_err(outdated)?
            .into_inner();
        if genesis.authority != *signed.claimed_key() {
            return Err(RosterError::NotAllowed);
        }
        if !genesis.home.is_consistent() {
            return Err(unknown(&genesis.home.id));
        }
        let digest = signed.digest();
        let mut policy = Policy::default();
        // The name is a valid one, so this always adds the project.
        if let Ok(name) = DEFAULT_PROJECT.parse::<Name>() {
            let spec = PolicySpec::Project(ProjectSpec::default());
            let object = PolicyObject::new(name, Labels::default(), None, &spec)?;
            policy.put(
                &object,
                spec,
                ObjectId::from_digest(&digest),
                genesis.created,
            );
        }
        let home = genesis.home;
        let root = Authority {
            name: home.name.clone(),
            assurance: genesis.assurance,
        };
        Ok(Self {
            fleet: FleetId::from_digest(&digest),
            epoch: Epoch(0),
            seq: 0,
            head: digest,
            latest: genesis.created,
            opening: digest,
            home: home.id,
            authorities: [(genesis.authority, root)].into(),
            former_authorities: BTreeSet::new(),
            former_nodes: BTreeMap::new(),
            facts: [(home.id, home.facts())].into(),
            nodes: [(home.id, home)].into(),
            relays: BTreeMap::new(),
            assurance: BTreeMap::new(),
            invites: BTreeMap::new(),
            barred: BTreeSet::new(),
            policy,
            passive: BTreeMap::new(),
        })
    }

    /// The state after a run of changes that follows genesis.
    pub fn replay<'a>(
        genesis: &Signed<Genesis>,
        changes: impl IntoIterator<Item = &'a Signed<Change>>,
    ) -> Result<Self, RosterError> {
        let mut state = Self::genesis(genesis)?;
        changes
            .into_iter()
            .try_for_each(|change| state.advance(change))?;
        Ok(state)
    }

    /// Takes one more change in. Checks the signature, the place in the chain, whether the signer
    /// may do this, the evidence and every reference. After an error the state is of no use.
    pub fn advance(&mut self, signed: &Signed<Change>) -> Result<(), RosterError> {
        let key = signed.claimed_key();
        let signer = Signer {
            authority: self.authorities.contains_key(key),
            home: self.home_key() == Some(key),
        };
        if !signer.authority && !signer.home {
            return Err(RosterError::NotAllowed);
        }
        let change = signed.verify(key).map_err(outdated)?.into_inner();
        if change.fleet != self.fleet {
            return Err(RosterError::WrongFleet);
        }
        let expected = self.seq + 1;
        if change.seq != expected {
            return Err(RosterError::OutOfOrder {
                expected,
                got: change.seq,
            });
        }
        if change.prev != self.head {
            return Err(RosterError::Fork);
        }
        let opens = matches!(change.op, RosterOp::TransferHome { .. });
        let epoch_fits = if opens {
            change.epoch > self.epoch
        } else {
            change.epoch == self.epoch
        };
        if !epoch_fits {
            return Err(RosterError::WrongEpoch {
                expected: Epoch(self.epoch.0.saturating_add(opens.into())),
                got: change.epoch,
            });
        }
        let digest = signed.digest();
        self.perform(change.op, signer, ObjectId::from_digest(&digest), change.at)?;
        self.epoch = change.epoch;
        self.seq = change.seq;
        self.head = digest;
        if opens {
            self.opening = self.head;
        }
        Ok(())
    }

    fn home_key(&self) -> Option<&PublicKey> {
        self.nodes.get(&self.home).map(|home| &home.sign_key)
    }

    /// What an operation that the home node signs would do. After an error the state is of no use.
    pub fn perform_as_home(&mut self, op: RosterOp, at: UnixMillis) -> Result<(), RosterError> {
        let key = self.home_key().ok_or(RosterError::NotAllowed)?;
        let home = Signer {
            authority: self.authorities.contains_key(key),
            home: true,
        };
        self.perform(op, home, ObjectId::DRAFT, at)
    }

    /// `object_id` is that of whatever the operation makes.
    fn perform(
        &mut self,
        op: RosterOp,
        by: Signer,
        object_id: ObjectId,
        at: UnixMillis,
    ) -> Result<(), RosterError> {
        let allowed = match &op {
            RosterOp::AddAuthority { .. }
            | RosterOp::RemoveAuthority { .. }
            | RosterOp::TransferHome { .. } => by.authority,
            RosterOp::RemoveNode { .. }
            | RosterOp::RevokeKey { .. }
            | RosterOp::RevokeInvite { .. } => by.authority || by.home,
            RosterOp::AddNode { .. }
            | RosterOp::AddKey { .. }
            | RosterOp::SetNode { .. }
            | RosterOp::SetRelay { .. }
            | RosterOp::DropRelay { .. }
            | RosterOp::PutPolicy(_)
            | RosterOp::DeletePolicy { .. }
            | RosterOp::PutPassive(_)
            | RosterOp::DropPassive { .. } => by.home,
        };
        if !allowed {
            return Err(RosterError::NotAllowed);
        }
        // Expiry is judged by this time, so a home node that could go back could use what expired.
        // Only an authority can end the reign of a clock that ran ahead.
        if matches!(op, RosterOp::TransferHome { .. }) {
            self.latest = at;
        } else if at.0.saturating_add(CLOCK_SKEW.0) < self.latest.0 {
            return Err(RosterError::Backdated);
        }
        self.latest = self.latest.max(at);
        match op {
            RosterOp::AddAuthority {
                key,
                name,
                assurance,
            } => {
                if self.authorities.contains_key(&key) {
                    return Err(exists(&name));
                }
                self.former_authorities.remove(&key);
                self.authorities.insert(key, Authority { name, assurance });
            }
            RosterOp::RemoveAuthority { key } => {
                self.authorities.remove(&key).ok_or_else(|| unknown(&key))?;
                if self.authorities.is_empty() {
                    return Err(RosterError::LastAuthority);
                }
                self.former_authorities.insert(key);
            }
            RosterOp::TransferHome { node } => {
                if !self.nodes.contains_key(&node) {
                    return Err(unknown(&node));
                }
                self.home = node;
            }
            RosterOp::AddNode { record, evidence } => self.add_node(record, &evidence, by, at)?,
            RosterOp::AddKey { key, evidence } => {
                self.add_key(&key, &evidence, by, object_id, at)?;
            }
            RosterOp::RemoveNode { node } => {
                if node == self.home {
                    return Err(RosterError::HomeStays);
                }
                if !self.remove_node(&node) {
                    return Err(unknown(&node));
                }
                self.former_nodes.insert(node, at);
            }
            RosterOp::RevokeKey { id } => {
                if !self.revoke_key(&id) {
                    return Err(unknown(&id));
                }
            }
            RosterOp::RevokeInvite { id } => match self.invites.get(&id) {
                Some(Spent::By(_)) => return Err(RosterError::InviteSpent),
                _ => drop(self.invites.insert(id, Spent::Revoked)),
            },
            RosterOp::SetNode {
                node,
                name,
                labels,
                pools,
                explicit_only,
                managed_by: _,
            } => {
                let taken = self
                    .nodes
                    .values()
                    .any(|other| other.name == name && other.id != node);
                if taken {
                    return Err(exists(&name));
                }
                let record = self.nodes.get_mut(&node).ok_or_else(|| unknown(&node))?;
                let before = std::mem::replace(&mut record.name, name);
                record.labels = labels;
                record.pools = pools;
                record.explicit_only = explicit_only;
                if before != record.name {
                    self.policy.rename_node(&before, &record.name);
                }
                self.facts.insert(node, record.facts());
            }
            RosterOp::SetRelay { relay, .. } => {
                if let Some(node) = relay.node.filter(|node| !self.nodes.contains_key(node)) {
                    return Err(unknown(&node));
                }
                self.relays.insert(relay.name.clone(), relay);
            }
            RosterOp::DropRelay { name } => {
                self.relays.remove(&name).ok_or_else(|| unknown(&name))?;
            }
            RosterOp::PutPolicy(object) => self.put_policy(&object, object_id, at)?,
            RosterOp::DeletePolicy { kind, name } => {
                // Whoever drops the change has to see which key it was about.
                if matches!(kind, PolicyKind::Device | PolicyKind::Token) {
                    return Err(RosterError::Policy(PolicyError::Invalid {
                        field: "kind",
                        reason: "a key is revoked and never deleted",
                    }));
                }
                self.policy.check_delete(kind, &name)?;
                self.policy.delete(kind, &name);
            }
            RosterOp::PutPassive(object) => {
                if object.is_a_right() {
                    return Err(RosterError::Policy(PolicyError::Invalid {
                        field: "kind",
                        reason: "it is about rights, which nobody may skip",
                    }));
                }
                let key = (object.kind.clone(), object.name.clone());
                let before = self.passive.get(&key);
                let entry = PassiveEntry::next(before, *object, object_id, at);
                self.passive.insert(key, entry);
            }
            RosterOp::DropPassive { kind, name } => {
                let key = (kind, name);
                if self.passive.remove(&key).is_none() {
                    return Err(unknown(&format_args!("{} {}", key.0, key.1)));
                }
            }
        }
        Ok(())
    }

    fn put_policy(
        &mut self,
        object: &PolicyObject,
        object_id: ObjectId,
        at: UnixMillis,
    ) -> Result<(), RosterError> {
        let mut read = object.read();
        let defaults = match &mut read.value {
            Some(PolicySpec::Project(project)) => Some(&mut project.defaults),
            Some(PolicySpec::Settings(fleet)) => Some(&mut fleet.defaults),
            _ => None,
        };
        if let Some(defaults) = defaults {
            // A newer version may allow more.
            let unusable = drop_unusable(defaults);
            let unusable = unusable.iter().map(|path| format!("defaults.{path}"));
            read.unknown.extend(unusable);
        }
        if let Some(spec) = &read.value
            && let Err(error) = self.policy.check(&object.name, spec, &self.facts)
        {
            if read.unknown.is_empty() {
                if matches!(object.kind, PolicyKind::Device | PolicyKind::Token) {
                    return Err(error.into());
                }
                // The home node refuses what breaks a rule. One that signs it has a newer version,
                // with another rule, and whatever takes rights away may come after this.
                read.unknown.insert(EVERYTHING.to_owned());
            }
            read.value = None;
        }
        let Some(spec) = &read.value else {
            // A key that is not on record could not be revoked either.
            if matches!(object.kind, PolicyKind::Device | PolicyKind::Token) {
                return Err(RosterError::Outdated);
            }
            self.policy.put_read(object, read, object_id, at);
            return Ok(());
        };
        // The approval of a key was about one user.
        let same_key = match spec {
            PolicySpec::Device(new) => (self.policy.devices.get(&object.name)).is_some_and(|old| {
                (old.spec.public_key, &old.spec.user) == (new.public_key, &new.user)
            }),
            PolicySpec::Token(new) => (self.policy.tokens.get(&object.name)).is_some_and(|old| {
                (old.spec.public_key, &old.spec.owner) == (new.public_key, &new.owner)
            }),
            _ => true,
        };
        if !same_key {
            return Err(RosterError::BadEvidence(
                "a key needs an approval of its own",
            ));
        }
        self.policy.put_read(object, read, object_id, at);
        Ok(())
    }

    fn add_node(
        &mut self,
        record: NodeRecord,
        evidence: &KeyEvidence,
        by: Signer,
        at: UnixMillis,
    ) -> Result<(), RosterError> {
        if !record.is_consistent() {
            return Err(RosterError::BadEvidence("the id is not that of the key"));
        }
        let clash = self.nodes.values().any(|node| {
            node.id == record.id
                || node.name == record.name
                || node.transport_key == record.transport_key
        });
        if clash {
            return Err(exists(&record.name));
        }
        match evidence {
            KeyEvidence::HomeAuthority if by.authority => {}
            KeyEvidence::Invite { invite, accept } => {
                let grant = self.open_invite(invite, at)?;
                let accept = accept.verify(&grant.key).map_err(outdated)?;
                let InviteKind::Node {
                    labels,
                    pools,
                    explicit_only,
                } = &grant.kind
                else {
                    return Err(RosterError::BadEvidence("the invite is not for a node"));
                };
                let as_invited = accept.invite == grant.id
                    && accept.name == record.name
                    && accept.sign_key == record.sign_key
                    && accept.transport_key == Some(record.transport_key)
                    && accept.arch == Some(record.arch)
                    && *labels == record.labels
                    && *pools == record.pools
                    && *explicit_only == record.explicit_only;
                if !as_invited {
                    return Err(RosterError::BadEvidence("the node is not the one invited"));
                }
                self.invites
                    .insert(grant.id, Spent::By(SignerId::Node(record.id)));
            }
            KeyEvidence::Binding(_) | KeyEvidence::HomeAuthority => {
                return Err(RosterError::BadEvidence("a node needs an invite"));
            }
        }
        self.facts.insert(record.id, record.facts());
        self.nodes.insert(record.id, record);
        Ok(())
    }

    fn add_key(
        &mut self,
        key: &KeyGrant,
        evidence: &KeyEvidence,
        by: Signer,
        object_id: ObjectId,
        at: UnixMillis,
    ) -> Result<(), RosterError> {
        if self.revoked(&key.id()) == Some(true) {
            return Err(RosterError::Revoked(key.id()));
        }
        let user = key.owner.user();
        self.find_named(user, key.roles_ceiling.as_ref())?;
        if !self.policy.users.contains_key(&user.name) {
            return Err(RosterError::Outdated);
        }
        let is_token = matches!(key.owner, KeyOwner::Token { .. });
        if is_token && key.roles_ceiling.is_some() {
            return Err(RosterError::BadEvidence("a token has roles and no ceiling"));
        }
        let by_authority = match evidence {
            KeyEvidence::HomeAuthority if by.authority => true,
            KeyEvidence::HomeAuthority => {
                return Err(RosterError::BadEvidence("the home is not an authority"));
            }
            KeyEvidence::Binding(binding) => {
                let binder = self.approver(binding.claimed_key(), key, at)?;
                let binding = binding.verify(binding.claimed_key()).map_err(outdated)?;
                if binding.fleet != self.fleet {
                    return Err(RosterError::WrongFleet);
                }
                if binding.not_after.is_some_and(|end| end < at) {
                    return Err(RosterError::BadEvidence("the approval has expired"));
                }
                if binding.after != self.generation_of(&key.id()) {
                    return Err(RosterError::BadEvidence(
                        "the key has changed since this approval; it needs a new one",
                    ));
                }
                let approved = &binding.grant;
                self.find_named(approved.owner.user(), approved.roles_ceiling.as_ref())?;
                if approved != key {
                    return Err(RosterError::BadEvidence("the approval is for another key"));
                }
                binder
            }
            KeyEvidence::Invite { invite, accept } => {
                let approver = self.approver(invite.claimed_key(), key, at)?;
                let grant = self.open_invite(invite, at)?;
                let accept = accept.verify(&grant.key).map_err(outdated)?;
                let as_invited = grant.kind
                    == InviteKind::Device {
                        user: user.clone(),
                        roles_ceiling: key.roles_ceiling.clone(),
                    }
                    && !is_token
                    && accept.invite == grant.id
                    && accept.name == key.name
                    && accept.sign_key == key.key;
                if !as_invited {
                    return Err(RosterError::BadEvidence("the key is not the one invited"));
                }
                self.invites.insert(grant.id, Spent::By(key.id()));
                approver
            }
        };
        self.put_key(key, by_authority, object_id, at)
    }

    /// Adds the policy object of an approved key. An authority may approve a known key again, to
    /// give it to another user or to change its limits. The name of a revoked key is free.
    fn put_key(
        &mut self,
        key: &KeyGrant,
        by_authority: bool,
        object_id: ObjectId,
        at: UnixMillis,
    ) -> Result<(), RosterError> {
        let id = key.id();
        let (kind, holder, known) = match &id {
            SignerId::Token(id) => (
                PolicyKind::Token,
                (self.policy.tokens.get(&key.name))
                    .map(|token| (SignerId::Token(token.spec.id()), token.revoked)),
                self.policy.token(id).is_some(),
            ),
            SignerId::Device(id) => (
                PolicyKind::Device,
                (self.policy.devices.get(&key.name))
                    .map(|device| (SignerId::Device(device.spec.id()), device.revoked)),
                self.policy.device(id).is_some(),
            ),
            SignerId::Node(_) => return Err(RosterError::BadEvidence("a node is not a key")),
        };
        let mut roles = Vec::new();
        let mut unread = BTreeSet::new();
        match holder {
            Some((holder, _)) if holder == id => {
                if !by_authority {
                    return Err(exists(&key.name));
                }
                // The approval may not have been about that part, as it is not about the roles.
                unread = self.policy.unknown_in(kind, &key.name).cloned().collect();
                if let Some(token) = self.policy.tokens.get(&key.name) {
                    roles.clone_from(&token.spec.roles);
                }
            }
            _ if known => return Err(exists(&id)),
            Some((_, false)) => return Err(exists(&key.name)),
            Some((holder, true)) => {
                self.assurance.remove(&holder);
                self.barred.insert(holder);
            }
            None => {}
        }
        let user = key.owner.user().name.clone();
        let spec = match key.owner {
            KeyOwner::Device { .. } => PolicySpec::Device(DeviceSpec {
                user,
                public_key: key.key,
                roles_ceiling: key.roles_ceiling.as_ref().map(|role| role.name.clone()),
                expires_at: key.not_after,
            }),
            KeyOwner::Token { .. } => PolicySpec::Token(TokenSpec {
                owner: user,
                public_key: key.key,
                roles,
                expires_at: key.not_after,
            }),
        };
        self.policy.check(&key.name, &spec, &self.facts)?;
        let object = PolicyObject::new(key.name.clone(), Labels::default(), None, &spec)?;
        let read = Read {
            value: Some(spec),
            unknown: unread,
        };
        self.policy.put_read(&object, read, object_id, at);
        self.assurance.insert(id, key.assurance);
        Ok(())
    }

    /// Whether `by` may approve the key. Returns whether it is an authority. A user's own device may
    /// approve more keys for that user, but none that can do more or lives longer than itself.
    fn approver(
        &self,
        by: &PublicKey,
        key: &KeyGrant,
        at: UnixMillis,
    ) -> Result<bool, RosterError> {
        if self.authorities.contains_key(by) {
            return Ok(true);
        }
        let device = self.device_of(by, key.owner.user(), at)?;
        let ceiling_fits = match (&device.roles_ceiling, &key.owner) {
            (None, _) => true,
            (Some(own), KeyOwner::Device { .. }) => is_named(key.roles_ceiling.as_ref(), own),
            (Some(_), KeyOwner::Token { .. }) => false,
        };
        let ends_first = match (device.expires_at, key.not_after) {
            (None, _) => true,
            (Some(own), Some(new)) => new <= own,
            (Some(_), None) => false,
        };
        if !ceiling_fits || !ends_first {
            return Err(RosterError::BadEvidence(
                "a device cannot approve a key that is stronger than itself",
            ));
        }
        Ok(false)
    }

    fn device_of(
        &self,
        key: &PublicKey,
        user: &UniqueName,
        at: UnixMillis,
    ) -> Result<&DeviceSpec, RosterError> {
        let user_is_active = self.policy.has(PolicyKind::User, user)
            && (self.policy.users.get(&user.name)).is_some_and(|user| !user.spec.disabled);
        let (name, device) = (self.policy.devices.iter())
            .filter(|(_, device)| user_is_active && !device.revoked)
            .find(|(_, device)| {
                device.spec.public_key == *key
                    && device.spec.user == user.name
                    && device.spec.expires_at.is_none_or(|end| end > at)
            })
            .ok_or(RosterError::BadEvidence(
                "signed by neither an authority nor a device of the user",
            ))?;
        if self.policy.gives_nothing(PolicyKind::Device, name) {
            return Err(RosterError::Outdated);
        }
        Ok(&device.spec)
    }

    /// An invite that somebody could still use.
    pub fn open_invite(
        &self,
        invite: &Signed<InviteGrant>,
        at: UnixMillis,
    ) -> Result<InviteGrant, RosterError> {
        let grant = self.valid_invite(invite, at)?;
        if self.invites.contains_key(&grant.id) {
            return Err(RosterError::InviteSpent);
        }
        Ok(grant)
    }

    /// Whether somebody has used the invite is for the caller to check.
    pub fn valid_invite(
        &self,
        invite: &Signed<InviteGrant>,
        at: UnixMillis,
    ) -> Result<InviteGrant, RosterError> {
        let grant = invite
            .verify(invite.claimed_key())
            .map_err(outdated)?
            .into_inner();
        if !self.authorities.contains_key(invite.claimed_key()) {
            let InviteKind::Device {
                user,
                roles_ceiling,
            } = &grant.kind
            else {
                return Err(RosterError::BadEvidence("only an authority invites nodes"));
            };
            let device = self.device_of(invite.claimed_key(), user, at)?;
            let fits = (device.roles_ceiling.as_ref())
                .is_none_or(|own| is_named(roles_ceiling.as_ref(), own));
            if !fits {
                return Err(RosterError::BadEvidence(
                    "a device cannot approve a key that is stronger than itself",
                ));
            }
        }
        if grant.fleet != self.fleet {
            return Err(RosterError::WrongFleet);
        }
        if grant.id != InviteGrant::id_of(&grant.key) {
            return Err(RosterError::BadEvidence("the id is not that of the key"));
        }
        if grant.not_after <= at {
            return Err(RosterError::InviteSpent);
        }
        if let InviteKind::Device {
            user,
            roles_ceiling,
        } = &grant.kind
        {
            self.find_named(user, roles_ceiling.as_ref())?;
        }
        Ok(grant)
    }

    /// Whoever approved a key meant one user and one role, and not the next ones of those names.
    pub fn find_named(
        &self,
        user: &UniqueName,
        ceiling: Option<&UniqueName>,
    ) -> Result<(), PolicyError> {
        self.policy.find(PolicyKind::User, user)?;
        ceiling.map_or(Ok(()), |role| self.policy.find(PolicyKind::Role, role))
    }

    fn remove_node(&mut self, node: &NodeId) -> bool {
        let Some(record) = self.nodes.remove(node) else {
            return false;
        };
        self.facts.remove(node);
        self.relays.retain(|_, relay| relay.node != Some(*node));
        self.policy.forget_node(record.id, &record.name);
        true
    }

    /// Whether a device or a token was revoked. `None` if the chain has never heard of it.
    pub fn revoked(&self, id: &SignerId) -> Option<bool> {
        if self.barred.contains(id) {
            return Some(true);
        }
        match id {
            SignerId::Token(id) => self.policy.token(id).map(|(_, token)| token.revoked),
            SignerId::Device(id) => self.policy.device(id).map(|(_, device)| device.revoked),
            SignerId::Node(_) => None,
        }
    }

    /// Of the entry that has the key now.
    pub fn generation_of(&self, id: &SignerId) -> Generation {
        let generation = match id {
            SignerId::Token(id) => self.policy.token(id).map(|(_, token)| token.generation),
            SignerId::Device(id) => (self.policy.device(id)).map(|(_, device)| device.generation),
            SignerId::Node(_) => None,
        };
        generation.unwrap_or(Generation(0))
    }

    /// Also a key that nobody has added yet: that takes back an approval of it.
    fn revoke_key(&mut self, id: &SignerId) -> bool {
        let name = match id {
            SignerId::Token(id) => self
                .policy
                .token(id)
                .map(|(name, _)| (PolicyKind::Token, name)),
            SignerId::Device(id) => {
                (self.policy.device(id)).map(|(name, _)| (PolicyKind::Device, name))
            }
            SignerId::Node(_) => None,
        };
        match name.map(|(kind, name)| (kind, name.clone())) {
            Some((kind, name)) => self.policy.delete(kind, &name),
            None if matches!(id, SignerId::Node(_)) => return false,
            None => drop(self.barred.insert(*id)),
        }
        true
    }

    /// What a tombstone removes. `accepted` is for one that this node took in before, whose
    /// authority may have been removed since.
    pub fn removal(
        &self,
        tombstone: &Signed<Tombstone>,
        accepted: bool,
    ) -> Result<Removed, RosterError> {
        let key = tombstone.claimed_key();
        let is_authority = self.authorities.contains_key(key)
            || (accepted && self.former_authorities.contains(key));
        if !is_authority {
            return Err(RosterError::NotAllowed);
        }
        let tombstone = tombstone.verify(key).map_err(outdated)?;
        if tombstone.fleet != self.fleet {
            return Err(RosterError::WrongFleet);
        }
        Ok(tombstone.what)
    }

    /// The change with which the home node takes a burial into the chain. `None` if the chain says
    /// it already, or if it is about the home itself, which only a transfer can replace.
    pub fn burial(&self, removed: &Removed) -> Option<RosterOp> {
        let of_signer = |id: &SignerId| match *id {
            SignerId::Node(node) => (node != self.home && self.nodes.contains_key(&node))
                .then_some(RosterOp::RemoveNode { node }),
            SignerId::Device(_) | SignerId::Token(_) => {
                (self.revoked(id) != Some(true)).then_some(RosterOp::RevokeKey { id: *id })
            }
        };
        match removed {
            Removed::Node(node) => of_signer(&SignerId::Node(*node)),
            Removed::Key(id) => of_signer(id),
            Removed::Invite(id) => match self.invites.get(id) {
                None => Some(RosterOp::RevokeInvite { id: *id }),
                Some(Spent::By(joined)) => of_signer(joined),
                Some(Spent::Revoked) => None,
            },
        }
    }

    /// Whether an authority removed the node without a change in the chain.
    pub fn is_buried(&self, node: &NodeId, buried: &BTreeSet<Removed>) -> bool {
        let id = SignerId::Node(*node);
        buried.iter().any(|removed| match removed {
            Removed::Node(removed) => removed == node,
            Removed::Key(removed) => *removed == id,
            Removed::Invite(invite) => self.invites.get(invite) == Some(&Spent::By(id)),
        })
    }

    /// The state without what authorities buried. Unlike a change in the chain, a burial never
    /// fails: what it names may be unknown here, or gone already.
    pub fn without(&self, buried: &BTreeSet<Removed>) -> Self {
        let mut rest = self.clone();
        let mut remove = |id: &SignerId| match id {
            SignerId::Node(node) => rest.remove_node(node),
            id => rest.revoke_key(id),
        };
        for removed in buried {
            match removed {
                Removed::Node(node) => drop(remove(&SignerId::Node(*node))),
                Removed::Key(id) => drop(remove(id)),
                Removed::Invite(id) => {
                    if let Some(Spent::By(joined)) = self.invites.get(id) {
                        remove(joined);
                    }
                }
            }
        }
        for removed in buried {
            if let Removed::Invite(id) = removed {
                rest.invites.entry(*id).or_insert(Spent::Revoked);
            }
        }
        rest
    }
}

#[cfg(test)]
mod tests {
    use berth_auth::{AclSpec, Privilege, RoleSpec, Subject, TokenRole, UserSpec};
    use berth_types::{Arch, DeviceId, TokenId};

    use super::*;
    use crate::{
        InviteAccept, KeyBinding, Origin, Roster,
        testing::{
            ALICE, ATTIC, BOB, CELLAR, CI, HOME, LATER, Lab, NOBODY, NOW, ROOT, accept_node,
            add_key, device, device_of, device_spec, invite, name, newer, node, node_invite,
            public, put, put_user, record, role, sign, token, token_of, token_spec, user,
        },
    };

    fn set_relay(relay: RelayRecord) -> RosterOp {
        RosterOp::SetRelay {
            relay,
            managed_by: None,
        }
    }

    fn device_id(n: u8) -> SignerId {
        SignerId::Device(DeviceId::from_digest(&public(n).digest()))
    }

    fn token_id(n: u8) -> SignerId {
        SignerId::Token(TokenId::from_digest(&public(n).digest()))
    }

    fn assert_no_evidence(result: Result<(), RosterError>, case: &str) {
        assert!(
            matches!(result, Err(RosterError::BadEvidence(_))),
            "{case}: {result:?}"
        );
    }

    #[test]
    fn a_home_node_cannot_go_back_in_time() {
        let mut lab = Lab::new();
        let at = |lab: &Lab, at| Change {
            at,
            ..lab.change(a_role())
        };
        let ahead = UnixMillis(NOW.0 + 500_000);
        lab.0.append(sign(HOME, &at(&lab, ahead))).unwrap();
        // Small steps do not add up.
        let within_skew = UnixMillis(ahead.0 - CLOCK_SKEW.0);
        for _ in 0..3 {
            lab.0.append(sign(HOME, &at(&lab, within_skew))).unwrap();
        }
        let too_early = UnixMillis(within_skew.0 - 1);
        let result = lab.0.append(sign(HOME, &at(&lab, too_early)));
        assert_eq!(result, Err(RosterError::Backdated));
        let checked = lab.roster().check(&a_role(), too_early);
        assert_eq!(checked, Err(RosterError::Backdated));
        let next = lab.roster().next(a_role(), too_early, Origin::Authority);
        assert_eq!(next.at, ahead);
        lab.0.append(sign(HOME, &next)).unwrap();

        lab.push(ROOT, RosterOp::TransferHome { node: node(ATTIC) });
        lab.push(ATTIC, a_role());
    }

    fn a_role() -> RosterOp {
        put("reader", &PolicySpec::Role(RoleSpec::default()))
    }

    #[test]
    fn genesis_makes_a_fleet_of_one_with_a_default_project() {
        let lab = Lab::new();
        let signed = lab.0.genesis();
        let roster = Roster::genesis(signed).unwrap();
        assert_eq!(roster.home(), node(HOME));
        assert_eq!(roster.nodes().count(), 1);
        assert_eq!(roster.head(), (Epoch(0), 0, signed.digest()));
        assert_eq!(roster.fleet_id(), FleetId::from_digest(&signed.digest()));
        let project = name(DEFAULT_PROJECT);
        assert!(roster.policy().contains(PolicyKind::Project, &project));

        let mut genesis = signed.peek_unverified().unwrap();
        let by_other = Roster::genesis(&sign(HOME, &genesis));
        assert_eq!(by_other, Err(RosterError::NotAllowed));
        genesis.home.id = node(ATTIC);
        let error = Roster::genesis(&sign(ROOT, &genesis)).unwrap_err();
        assert_eq!(error, RosterError::Unknown(node(ATTIC).to_string()));
    }

    #[test]
    fn an_object_has_the_id_of_the_change_that_made_it() {
        let mut lab = Lab::new();
        let id = |lab: &Lab, kind, called| {
            let unique = lab.roster().policy().unique(kind, &name(called));
            unique.map(|unique| unique.id)
        };
        let head = |lab: &Lab| Some(ObjectId::from_digest(&lab.roster().head().2));
        let genesis = ObjectId::from_digest(&lab.0.genesis().digest());
        assert_eq!(
            id(&lab, PolicyKind::Project, DEFAULT_PROJECT),
            Some(genesis)
        );

        lab.push(HOME, put_user("carol"));
        let first = head(&lab);
        assert_eq!(id(&lab, PolicyKind::User, "carol"), first);
        lab.push(HOME, put_user("carol"));
        assert_eq!(id(&lab, PolicyKind::User, "carol"), first);

        let carols = device_of(lab.user("carol"), "phone", 30);
        let op = add_key(&carols, lab.binding(ROOT, &carols));
        lab.push(HOME, op);
        assert_eq!(id(&lab, PolicyKind::Device, "phone"), head(&lab));

        let (kind, carol) = (PolicyKind::User, name("carol"));
        lab.push(HOME, RosterOp::DeletePolicy { kind, name: carol });
        assert_eq!(id(&lab, kind, "carol"), None);
        lab.push(HOME, put_user("carol"));
        assert_eq!(id(&lab, kind, "carol"), head(&lab));
        assert_ne!(id(&lab, kind, "carol"), first);
    }

    #[test]
    fn a_version_that_cannot_read_an_object_agrees_about_its_id() {
        let mut lab = Lab::new();
        lab.push(
            HOME,
            raw(PolicyKind::User, "carol", r#"{"disabled":"later"}"#),
        );
        let made = ObjectId::from_digest(&lab.roster().head().2);
        assert!(!lab.roster().policy().users.contains_key(&name("carol")));
        lab.push(HOME, put_user("carol"));
        let carol = lab
            .roster()
            .policy()
            .unique(PolicyKind::User, &name("carol"));
        assert_eq!(carol.unwrap().id, made);
    }

    #[test]
    fn a_change_must_fit_its_place_in_the_chain() {
        type Bend = fn(&mut Change);
        let lab = Lab::new();
        let good = lab.change(a_role());
        let seq = good.seq;
        let out_of_order = |got| RosterError::OutOfOrder { expected: seq, got };
        let table: [(Bend, RosterError); 5] = [
            (|c| c.fleet = FleetId::new([1; 16]), RosterError::WrongFleet),
            (|c| c.seq += 1, out_of_order(seq + 1)),
            (|c| c.seq -= 1, out_of_order(seq - 1)),
            (|c| c.prev = Blake3::of(b"other"), RosterError::Fork),
            (
                |c| c.epoch = Epoch(1),
                RosterError::WrongEpoch {
                    expected: Epoch(0),
                    got: Epoch(1),
                },
            ),
        ];
        let mut roster = lab.roster().clone();
        for (bend, expected) in table {
            let mut bent = good.clone();
            bend(&mut bent);
            assert_eq!(roster.apply(&sign(HOME, &bent)), Err(expected));
            assert_eq!(roster, *lab.roster());
        }
        let same_epoch = Change {
            epoch: Epoch(0),
            ..lab.change(RosterOp::TransferHome { node: node(ATTIC) })
        };
        let result = roster.apply(&sign(ROOT, &same_epoch));
        assert!(
            matches!(result, Err(RosterError::WrongEpoch { .. })),
            "{result:?}"
        );
        roster.apply(&sign(HOME, &good)).unwrap();
        let again = roster.apply(&sign(HOME, &good));
        let expected = RosterError::OutOfOrder {
            expected: seq + 1,
            got: seq,
        };
        assert_eq!(again, Err(expected));
    }

    /// Each kind of change with whether an authority and the home node may sign it.
    #[test]
    fn every_change_needs_the_right_signer() {
        let lab = Lab::new();
        let carol = device("alice", "alice-phone", 30);
        let new_node = record(4, "shed");
        let relay = RelayRecord {
            name: name("relay"),
            url: "https://relay.example".into(),
            host_hints: Vec::new(),
            node: None,
            disabled: false,
        };
        let table = [
            (
                RosterOp::AddAuthority {
                    key: public(11),
                    name: name("spare"),
                    assurance: Assurance::Hardware,
                },
                true,
                false,
            ),
            (RosterOp::RemoveAuthority { key: public(ROOT) }, true, false),
            (RosterOp::TransferHome { node: node(ATTIC) }, true, false),
            (lab.join(&new_node, 42), false, true),
            (add_key(&carol, lab.binding(ROOT, &carol)), false, true),
            (RosterOp::RemoveNode { node: node(ATTIC) }, true, true),
            (RosterOp::RevokeKey { id: token_id(CI) }, true, true),
            (
                RosterOp::RevokeInvite {
                    id: InviteId::new([4; 16]),
                },
                true,
                true,
            ),
            (
                RosterOp::SetNode {
                    node: node(ATTIC),
                    name: name("loft"),
                    labels: Labels::default(),
                    pools: BTreeSet::new(),
                    explicit_only: true,
                    managed_by: None,
                },
                false,
                true,
            ),
            (set_relay(relay), false, true),
            (
                RosterOp::DropRelay {
                    name: name("relay"),
                },
                false,
                true,
            ),
            (a_role(), false, true),
            (
                RosterOp::DeletePolicy {
                    kind: PolicyKind::User,
                    name: name("bob"),
                },
                false,
                true,
            ),
        ];
        for (op, authority, home) in table {
            for (by, allowed) in [
                (ROOT, authority),
                (HOME, home),
                (ATTIC, false),
                (ALICE, false),
                (NOBODY, false),
            ] {
                let result = lab.clone().try_push(by, op.clone());
                let refused = result == Err(RosterError::NotAllowed);
                assert_eq!(refused, !allowed, "{op:?} by {by}: {result:?}");
            }
        }
    }

    #[test]
    fn a_node_joins_only_as_it_was_invited() {
        type Bend = fn(&mut InviteGrant, &mut InviteAccept, &mut NodeRecord);
        let table: [(&str, Bend); 14] = [
            ("another name", |_, _, r| r.name = name("barn")),
            ("another key", |_, _, r| {
                r.sign_key = public(NOBODY);
                r.id = node(NOBODY);
            }),
            ("another transport key", |_, _, r| r.transport_key = [9; 32]),
            ("no transport key", |_, a, _| a.transport_key = None),
            ("another arch", |_, _, r| r.arch = Arch::Aarch64),
            ("no arch", |_, a, _| a.arch = None),
            ("a label", |_, _, r| {
                r.labels = Labels([("a".parse().unwrap(), "b".parse().unwrap())].into());
            }),
            ("another pool", |_, _, r| r.pools = [name("ssd")].into()),
            ("explicit only", |_, _, r| r.explicit_only = true),
            ("another id", |_, _, r| r.id = node(NOBODY)),
            ("another invite", |_, a, _| {
                a.invite = InviteId::new([1; 16])
            }),
            ("a stolen id", |g, a, _| {
                g.id = InviteId::new([1; 16]);
                a.invite = g.id;
            }),
            ("a device's invite", |g, _, _| {
                g.kind = InviteKind::Device {
                    user: user("alice"),
                    roles_ceiling: None,
                };
            }),
            ("another one-time key", |g, a, _| {
                g.key = public(43);
                g.id = InviteGrant::id_of(&g.key);
                a.invite = g.id;
            }),
        ];
        let lab = Lab::new();
        let shed = record(4, "shed");
        let evidence = |invite, accept| KeyEvidence::Invite { invite, accept };
        for (case, bend) in table {
            let mut grant = node_invite(lab.fleet(), 42, &shed);
            let mut accept = accept_node(42, &shed);
            let mut record = shed.clone();
            bend(&mut grant, &mut accept, &mut record);
            let op = RosterOp::AddNode {
                record,
                evidence: evidence(sign(ROOT, &grant), sign(42, &accept)),
            };
            let result = lab.clone().try_push(HOME, op);
            let refused = matches!(
                result,
                Err(RosterError::BadEvidence(_) | RosterError::Signature(VerifyError::WrongKey))
            );
            assert!(refused, "{case}: {result:?}");
        }

        let with = |by: u8, grant: &InviteGrant| RosterOp::AddNode {
            record: shed.clone(),
            evidence: evidence(sign(by, grant), sign(42, &accept_node(42, &shed))),
        };
        let grant = node_invite(lab.fleet(), 42, &shed);
        for by in [HOME, ALICE, NOBODY] {
            assert_no_evidence(lab.clone().try_push(HOME, with(by, &grant)), "the inviter");
        }
        let elsewhere = node_invite(FleetId::new([1; 16]), 42, &shed);
        let result = lab.clone().try_push(HOME, with(ROOT, &elsewhere));
        assert_eq!(result, Err(RosterError::WrongFleet));
        let old = InviteGrant {
            not_after: NOW,
            ..grant.clone()
        };
        let result = lab.clone().try_push(HOME, with(ROOT, &old));
        assert_eq!(result, Err(RosterError::InviteSpent));

        let mut joined = lab.clone();
        joined.push(HOME, with(ROOT, &grant));
        assert_eq!(joined.roster().peer(&[4; 32]), Some(&shed));
        assert_eq!(
            joined.roster().joined_with(&grant.id),
            Some(SignerId::Node(shed.id))
        );
    }

    #[test]
    fn an_invite_works_once_and_not_after_it_was_revoked() {
        let mut lab = Lab::new();
        let used = lab.try_push(HOME, lab.join(&record(4, "shed"), 40));
        assert_eq!(used, Err(RosterError::InviteSpent));

        let id = InviteGrant::id_of(&public(42));
        lab.push(HOME, RosterOp::RevokeInvite { id });
        let revoked = lab.try_push(HOME, lab.join(&record(4, "shed"), 42));
        assert_eq!(revoked, Err(RosterError::InviteSpent));

        // Whoever wants the node gone has to remove the node.
        let id = InviteGrant::id_of(&public(40));
        let result = lab.try_push(HOME, RosterOp::RevokeInvite { id });
        assert_eq!(result, Err(RosterError::InviteSpent));
    }

    #[test]
    fn nodes_do_not_share_names_or_keys() {
        let lab = Lab::new();
        let same_transport = NodeRecord {
            transport_key: [ATTIC; 32],
            ..record(4, "shed")
        };
        for twin in [record(4, "attic"), record(ATTIC, "shed"), same_transport] {
            let result = lab.clone().try_push(HOME, lab.join(&twin, 42));
            assert_eq!(result, Err(RosterError::Exists(twin.name.to_string())));
        }
        let rename = RosterOp::SetNode {
            node: node(ATTIC),
            name: name("cellar"),
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
            managed_by: None,
        };
        let result = lab.clone().try_push(HOME, rename);
        assert_eq!(result, Err(RosterError::Exists("cellar".into())));
    }

    #[test]
    fn a_key_needs_an_approval_for_exactly_that_key() {
        type Bend = fn(&mut KeyBinding);
        let table: [(&str, Bend); 8] = [
            ("another name", |b| b.grant.name = name("other")),
            ("another key", |b| b.grant.key = public(NOBODY)),
            ("another user", |b| {
                b.grant.owner = KeyOwner::Device { user: user("bob") };
            }),
            ("another kind", |b| {
                b.grant.owner = KeyOwner::Token {
                    user: user("alice"),
                };
            }),
            ("another assurance", |b| {
                b.grant.assurance = Assurance::Software;
            }),
            ("a ceiling", |b| {
                b.grant.roles_ceiling = Some(role("viewer"))
            }),
            ("an end", |b| b.grant.not_after = Some(LATER)),
            ("a later state of the key", |b| b.after = Generation(1)),
        ];
        let lab = Lab::new();
        let phone = device("alice", "alice-phone", 30);
        let binding = KeyBinding {
            fleet: lab.fleet(),
            grant: phone.clone(),
            after: Generation(0),
            not_after: None,
        };
        let bound = |by: u8, binding: &KeyBinding| {
            let evidence = KeyEvidence::Binding(sign(by, binding));
            lab.clone().try_push(HOME, add_key(&phone, evidence))
        };
        for (case, bend) in table {
            let mut bent = binding.clone();
            bend(&mut bent);
            assert_no_evidence(bound(ROOT, &bent), case);
        }
        let elsewhere = KeyBinding {
            fleet: FleetId::new([1; 16]),
            ..binding.clone()
        };
        assert_eq!(bound(ROOT, &elsewhere), Err(RosterError::WrongFleet));
        let old = KeyBinding {
            after: Generation(0),
            not_after: Some(UnixMillis(NOW.0 - 1)),
            ..binding.clone()
        };
        assert_no_evidence(bound(ROOT, &old), "an old approval");

        // The user's own token approves nothing, and neither does another user or a node.
        for by in [HOME, BOB, CI, NOBODY] {
            assert_no_evidence(bound(by, &binding), &format!("approved by {by}"));
        }
        for by in [ROOT, ALICE] {
            assert_eq!(bound(by, &binding), Ok(()));
        }

        let limited = KeyGrant {
            roles_ceiling: Some(role("viewer")),
            ..token("alice", "robot", 31)
        };
        let op = add_key(&limited, lab.binding(ROOT, &limited));
        assert_no_evidence(
            lab.clone().try_push(HOME, op),
            "a limit that would do nothing",
        );
    }

    #[test]
    fn the_word_of_the_home_node_counts_only_if_it_is_an_authority() {
        let mut lab = Lab::new();
        let phone = device("alice", "alice-phone", 30);
        let add_device = add_key(&phone, KeyEvidence::HomeAuthority);
        let add_node = RosterOp::AddNode {
            record: record(4, "shed"),
            evidence: KeyEvidence::HomeAuthority,
        };
        for op in [&add_device, &add_node] {
            assert_no_evidence(lab.clone().try_push(HOME, op.clone()), "the home");
        }
        let promote = RosterOp::AddAuthority {
            key: public(HOME),
            name: name("home"),
            assurance: Assurance::Software,
        };
        lab.push(ROOT, promote);
        lab.push(HOME, add_device);
        lab.push(HOME, add_node);
        assert_eq!(
            lab.roster().assurance(&device_id(30)),
            Some(Assurance::Hardware)
        );
    }

    #[test]
    fn a_device_cannot_approve_more_than_it_has() {
        let mut lab = Lab::new();
        let tablet = KeyGrant {
            roles_ceiling: Some(role("viewer")),
            not_after: Some(LATER),
            ..device("alice", "alice-tablet", 30)
        };
        lab.push(HOME, add_key(&tablet, lab.binding(ALICE, &tablet)));

        let same = KeyGrant {
            name: name("second"),
            key: public(31),
            ..tablet.clone()
        };
        let table = [
            ("the same", same.clone(), true),
            (
                "no ceiling",
                KeyGrant {
                    roles_ceiling: None,
                    ..same.clone()
                },
                false,
            ),
            (
                "another ceiling",
                KeyGrant {
                    roles_ceiling: Some(role("operator")),
                    ..same.clone()
                },
                false,
            ),
            (
                "no end",
                KeyGrant {
                    not_after: None,
                    ..same.clone()
                },
                false,
            ),
            (
                "a later end",
                KeyGrant {
                    not_after: Some(UnixMillis(LATER.0 + 1)),
                    ..same.clone()
                },
                false,
            ),
            (
                "a token",
                KeyGrant {
                    not_after: Some(NOW),
                    ..token("alice", "second", 31)
                },
                false,
            ),
        ];
        for (case, grant, allowed) in table {
            let op = add_key(&grant, lab.binding(30, &grant));
            let result = lab.clone().try_push(HOME, op);
            if allowed {
                assert_eq!(result, Ok(()), "{case}");
            } else {
                assert_no_evidence(result, case);
            }
        }

        let ended = KeyGrant {
            not_after: Some(NOW),
            ..device("alice", "alice-old", 32)
        };
        let mut late = lab.clone();
        late.push(HOME, add_key(&ended, lab.binding(ROOT, &ended)));
        let short = KeyGrant {
            not_after: Some(NOW),
            ..device("alice", "second", 31)
        };
        let op = add_key(&short, lab.binding(32, &short));
        assert_no_evidence(late.try_push(HOME, op), "an expired device");

        let op = add_key(&same, lab.binding(30, &same));
        lab.push(HOME, RosterOp::RevokeKey { id: device_id(30) });
        assert_no_evidence(lab.clone().try_push(HOME, op), "a revoked device");
    }

    #[test]
    fn a_user_invites_a_device_of_their_own() {
        let lab = Lab::new();
        let phone = device("alice", "alice-phone", 30);
        let kind = |of: &str| InviteKind::Device {
            user: user(of),
            roles_ceiling: None,
        };
        let accept = InviteAccept {
            transport_key: None,
            arch: None,
            name: phone.name.clone(),
            sign_key: phone.key,
            invite: InviteGrant::id_of(&public(42)),
        };
        let add = |by: u8, kind: InviteKind, accept: &InviteAccept| {
            let evidence = KeyEvidence::Invite {
                invite: sign(by, &invite(lab.fleet(), 42, kind)),
                accept: sign(42, accept),
            };
            lab.clone().try_push(HOME, add_key(&phone, evidence))
        };
        assert_eq!(add(ALICE, kind("alice"), &accept), Ok(()));
        assert_eq!(add(ROOT, kind("alice"), &accept), Ok(()));
        assert_no_evidence(add(BOB, kind("alice"), &accept), "another user");
        assert_no_evidence(add(BOB, kind("bob"), &accept), "an invite for another user");
        let other_key = InviteAccept {
            sign_key: public(31),
            ..accept.clone()
        };
        assert_no_evidence(add(ALICE, kind("alice"), &other_key), "another key");
        let node_kind = node_invite(lab.fleet(), 42, &record(4, "shed")).kind;
        assert_no_evidence(add(ROOT, node_kind, &accept), "a node's invite");

        let with = |grant: &KeyGrant| {
            let accept = InviteAccept {
                name: grant.name.clone(),
                sign_key: grant.key,
                ..accept.clone()
            };
            let evidence = KeyEvidence::Invite {
                invite: sign(ALICE, &invite(lab.fleet(), 42, kind("alice"))),
                accept: sign(42, &accept),
            };
            add_key(grant, evidence)
        };
        let mut used = lab.clone();
        used.push(HOME, with(&phone));
        let second = with(&device("alice", "alice-watch", 31));
        assert_eq!(used.try_push(HOME, second), Err(RosterError::InviteSpent));
    }

    /// Everything that somebody can have signed for a phone and a token of carol, with the changes
    /// that would use it.
    fn signed_for(lab: &Lab, carol: &UniqueName, ceiling: Option<UniqueName>) -> Vec<RosterOp> {
        let phone = KeyGrant {
            roles_ceiling: ceiling.clone(),
            ..device_of(carol.clone(), "phone", 30)
        };
        let robot = token_of(carol.clone(), "robot", 31);
        let kind = InviteKind::Device {
            user: carol.clone(),
            roles_ceiling: ceiling,
        };
        let accept = InviteAccept {
            transport_key: None,
            arch: None,
            name: phone.name.clone(),
            sign_key: phone.key,
            invite: InviteGrant::id_of(&public(42)),
        };
        let invited = KeyEvidence::Invite {
            invite: sign(ROOT, &invite(lab.fleet(), 42, kind)),
            accept: sign(42, &accept),
        };
        vec![
            add_key(&phone, invited),
            add_key(&phone, lab.binding(ROOT, &phone)),
            add_key(&robot, lab.binding(ROOT, &robot)),
        ]
    }

    #[test]
    fn what_was_signed_for_a_user_is_not_for_the_next_one_of_that_name() {
        let mut lab = Lab::new();
        let delete = |kind, called| RosterOp::DeletePolicy {
            kind,
            name: name(called),
        };
        lab.push(HOME, put_user("carol"));
        let first = lab.user("carol");
        let old = signed_for(&lab, &first, None);
        for op in &old {
            assert_eq!(lab.clone().try_push(HOME, op.clone()), Ok(()));
        }
        lab.push(HOME, delete(PolicyKind::User, "carol"));
        let gone = PolicyError::Unknown {
            kind: "user",
            name: name("carol"),
        };
        for op in &old {
            let result = lab.clone().try_push(HOME, op.clone());
            assert_eq!(result, Err(gone.clone().into()));
        }

        lab.push(HOME, put_user("carol"));
        let replaced = PolicyError::Replaced {
            kind: "user",
            name: name("carol"),
        };
        for op in &old {
            let result = lab.clone().try_push(HOME, op.clone());
            assert_eq!(result, Err(replaced.clone().into()));
        }
        // Whoever says that it is for the new one breaks the signature.
        let new = signed_for(&lab, &lab.user("carol"), None);
        for (old, new) in old.iter().zip(&new) {
            let (RosterOp::AddKey { evidence, .. }, RosterOp::AddKey { key, .. }) = (old, new)
            else {
                unreachable!()
            };
            let result = lab.clone().try_push(HOME, add_key(key, evidence.clone()));
            assert!(result.is_err(), "{result:?}");
            assert_eq!(lab.clone().try_push(HOME, new.clone()), Ok(()));
        }
    }

    #[test]
    fn a_ceiling_is_one_role_and_not_the_next_one_of_that_name() {
        let mut lab = Lab::new();
        let kind = PolicyKind::Role;
        lab.push(HOME, a_role());
        let reader = lab.role("reader");
        let old = signed_for(&lab, &lab.user("alice"), Some(reader));
        lab.clone().push(HOME, old[0].clone());
        let name = name("reader");
        lab.push(HOME, RosterOp::DeletePolicy { kind, name });
        let wide = RoleSpec {
            privileges: [berth_auth::Privilege::AccessModify].into(),
            ..RoleSpec::default()
        };
        lab.push(HOME, put("reader", &PolicySpec::Role(wide)));
        for op in &old[..2] {
            let result = lab.clone().try_push(HOME, op.clone());
            assert!(
                matches!(
                    result,
                    Err(RosterError::Policy(PolicyError::Replaced {
                        kind: "role",
                        ..
                    }))
                ),
                "{result:?}"
            );
        }
    }

    #[test]
    fn a_disabled_user_approves_nothing() {
        let mut lab = Lab::new();
        let disabled = UserSpec {
            disabled: true,
            ..UserSpec::default()
        };
        lab.push(HOME, put("alice", &PolicySpec::User(disabled)));
        let phone = device("alice", "alice-phone", 30);
        let op = add_key(&phone, lab.binding(ALICE, &phone));
        assert_no_evidence(lab.try_push(HOME, op), "disabled");
    }

    #[test]
    fn a_revoked_key_never_comes_back() {
        let mut lab = Lab::new();
        let old = token("alice", "ci", CI);
        let mut spec = token_spec(&old);
        spec.roles.push(TokenRole {
            path: "/".parse().unwrap(),
            role: name("admin"),
            propagate: true,
        });
        let declared = put("ci", &PolicySpec::Token(spec));
        lab.push(HOME, declared.clone());
        let again = add_key(&old, lab.binding(ROOT, &old));
        lab.push(HOME, RosterOp::RevokeKey { id: token_id(CI) });
        lab.push(HOME, declared);
        assert!(lab.roster().policy().tokens[&name("ci")].revoked);
        let gone = |result| assert_eq!(result, Err(RosterError::Revoked(token_id(CI))));
        gone(lab.clone().try_push(HOME, again.clone()));

        // The name is free, for a key that starts with nothing.
        let entry = AclSpec {
            path: "/".parse().unwrap(),
            subject: Subject::Token(name("ci")),
            role: name("admin"),
            propagate: true,
        };
        lab.push(HOME, put("robots", &PolicySpec::Acl(entry)));
        let new = token("alice", "ci", 30);
        lab.push(HOME, add_key(&new, lab.binding(ROOT, &new)));
        assert!(lab.roster().policy().acl.is_empty());
        assert!(
            lab.roster().policy().tokens[&name("ci")]
                .spec
                .roles
                .is_empty()
        );
        gone(lab.clone().try_push(HOME, again));
        let renamed = token("alice", "ci-old", CI);
        gone(
            lab.clone()
                .try_push(HOME, add_key(&renamed, lab.binding(ROOT, &renamed))),
        );
        lab.push(HOME, RosterOp::RevokeKey { id: token_id(30) });
        gone(lab.try_push(HOME, add_key(&old, lab.binding(ROOT, &old))));
    }

    #[test]
    fn an_approval_that_was_taken_back_lets_no_key_in() {
        let mut lab = Lab::new();
        let id = device_id(30);
        let phone = device("alice", "alice-phone", 30);
        let approved = add_key(&phone, lab.binding(ROOT, &phone));
        let mut buried = lab.clone();
        lab.push(HOME, RosterOp::RevokeKey { id });
        assert_eq!(lab.roster().is_revoked(&id), Some(true));
        let refused = Err(RosterError::Revoked(id));
        assert_eq!(lab.clone().try_push(HOME, approved.clone()), refused);
        let renamed = device("alice", "another", 30);
        for by in [ROOT, ALICE] {
            let again = add_key(&renamed, lab.binding(by, &renamed));
            assert_eq!(lab.clone().try_push(HOME, again), refused);
        }

        // An authority says it without the home node, which then signs the same.
        buried.bury(Removed::Key(id));
        assert_eq!(buried.roster().is_revoked(&id), Some(true));
        let pending = buried.roster().pending_burials();
        assert_eq!(pending, [RosterOp::RevokeKey { id }]);
        buried.push(HOME, pending[0].clone());
        assert_eq!(buried.roster().pending_burials(), []);
        assert_eq!(buried.try_push(HOME, approved), refused);
    }

    #[test]
    fn an_earlier_approval_does_not_undo_a_later_one() {
        let mut lab = Lab::new();
        let wide = device("alice", "alice-phone", 30);
        let limited = KeyGrant {
            roles_ceiling: Some(role("viewer")),
            ..wide.clone()
        };
        let first = add_key(&wide, lab.binding(ROOT, &wide));
        lab.push(HOME, first.clone());
        // Two that were made for the same state of the key: the first one counts.
        let spare = add_key(&wide, lab.binding(ROOT, &wide));
        lab.push(HOME, add_key(&limited, lab.binding(ROOT, &limited)));
        for kept in [first, spare] {
            assert_no_evidence(lab.clone().try_push(HOME, kept), "an approval from before");
        }
        let ceiling = |lab: &Lab| {
            let phone = &lab.roster().policy().devices[&name("alice-phone")];
            phone.spec.roles_ceiling.clone()
        };
        assert_eq!(ceiling(&lab), Some(name("viewer")));
        lab.push(HOME, add_key(&wide, lab.binding(ROOT, &wide)));
        assert_eq!(ceiling(&lab), None);
    }

    #[test]
    fn only_an_authority_approves_a_known_key_again() {
        let mut lab = Lab::new();
        let limited = KeyGrant {
            roles_ceiling: Some(role("viewer")),
            ..device("alice", "alice-laptop", ALICE)
        };
        let by_itself = add_key(&limited, lab.binding(ALICE, &limited));
        let result = lab.try_push(HOME, by_itself);
        assert_eq!(result, Err(RosterError::Exists("alice-laptop".into())));
        lab.push(HOME, add_key(&limited, lab.binding(ROOT, &limited)));
        let spec = &lab.roster().policy().devices[&name("alice-laptop")].spec;
        assert_eq!(spec.roles_ceiling, Some(name("viewer")));

        let twice = device("alice", "alice-other", ALICE);
        let result = lab.try_push(HOME, add_key(&twice, lab.binding(ROOT, &twice)));
        assert!(matches!(result, Err(RosterError::Exists(_))), "{result:?}");

        let taken = device("alice", "alice-laptop", 30);
        let result = lab.try_push(HOME, add_key(&taken, lab.binding(ROOT, &taken)));
        assert_eq!(result, Err(RosterError::Exists("alice-laptop".into())));
    }

    #[test]
    fn policy_cannot_bring_in_or_hand_over_a_key() {
        let mut lab = Lab::new();
        let laptop = device("alice", "alice-laptop", ALICE);
        let spec = device_spec(&laptop);
        let mut put_device = |called: &str, spec: &DeviceSpec| {
            lab.try_push(HOME, put(called, &PolicySpec::Device(spec.clone())))
        };
        let narrower = DeviceSpec {
            roles_ceiling: Some(name("viewer")),
            ..spec.clone()
        };
        assert_eq!(put_device("alice-laptop", &narrower), Ok(()));
        assert_no_evidence(put_device("other", &spec), "another name");
        let table: [fn(&mut DeviceSpec); 2] = [
            |spec| spec.public_key = public(30),
            |spec| spec.user = name("bob"),
        ];
        for bend in table {
            let mut bent = spec.clone();
            bend(&mut bent);
            assert_no_evidence(put_device("alice-laptop", &bent), "bent");
        }
        let mut stolen = token_spec(&token("alice", "ci", CI));
        stolen.owner = name("bob");
        let result = lab.try_push(HOME, put("ci", &PolicySpec::Token(stolen)));
        assert_no_evidence(result, "a stolen token");

        let delete = RosterOp::DeletePolicy {
            kind: PolicyKind::Token,
            name: name("ci"),
        };
        let result = lab.try_push(HOME, delete);
        assert!(matches!(result, Err(RosterError::Policy(_))), "{result:?}");
    }

    #[test]
    fn references_must_exist() {
        let lab = Lab::new();
        let carol = device("carol", "phone", 30);
        let stranger = AclSpec {
            path: "/".parse().unwrap(),
            subject: Subject::User(name("carol")),
            role: name("admin"),
            propagate: true,
        };
        let ops = [
            RosterOp::RemoveAuthority {
                key: public(NOBODY),
            },
            RosterOp::TransferHome { node: node(NOBODY) },
        ];
        let by_root = ops.into_iter().map(|op| (ROOT, op));
        let ops = [
            RosterOp::RemoveNode { node: node(NOBODY) },
            RosterOp::RevokeKey {
                id: SignerId::Node(node(ATTIC)),
            },
            RosterOp::DropRelay {
                name: name("relay"),
            },
            set_relay(RelayRecord {
                name: name("relay"),
                url: "https://relay.example".into(),
                host_hints: Vec::new(),
                node: Some(node(NOBODY)),
                disabled: false,
            }),
        ];
        for (by, op) in by_root.chain(ops.into_iter().map(|op| (HOME, op))) {
            let result = lab.clone().try_push(by, op.clone());
            assert!(
                matches!(result, Err(RosterError::Unknown(_))),
                "{op:?}: {result:?}"
            );
        }
        let of_stranger = [
            put("x", &PolicySpec::Acl(stranger)),
            add_key(&carol, lab.binding(ROOT, &carol)),
        ];
        for op in of_stranger {
            let result = lab.roster().check(&op, NOW);
            let unknown = Err(RosterError::Policy(PolicyError::Unknown {
                kind: "user",
                name: name("carol"),
            }));
            assert_eq!(result, unknown);
        }
    }

    #[test]
    fn a_fleet_keeps_its_last_authority_and_its_home() {
        let mut lab = Lab::new();
        let result = lab.try_push(ROOT, RosterOp::RemoveAuthority { key: public(ROOT) });
        assert_eq!(result, Err(RosterError::LastAuthority));
        let result = lab.try_push(ROOT, RosterOp::RemoveNode { node: node(HOME) });
        assert_eq!(result, Err(RosterError::HomeStays));

        lab.push(ROOT, RosterOp::TransferHome { node: node(CELLAR) });
        assert_eq!(lab.roster().home(), node(CELLAR));
        assert_eq!(lab.roster().head().0, Epoch(1));
        let result = lab.try_push(HOME, a_role());
        assert_eq!(result, Err(RosterError::NotAllowed));
        lab.push(CELLAR, RosterOp::RemoveNode { node: node(HOME) });
        assert_eq!(lab.roster().node(&node(HOME)), None);
    }

    #[test]
    fn a_removed_node_leaves_nothing_behind() {
        let mut lab = Lab::new();
        let user = UserSpec {
            local_uids: [(name("attic"), 1000)].into(),
            ..UserSpec::default()
        };
        lab.push(HOME, put("alice", &PolicySpec::User(user)));
        let rename = RosterOp::SetNode {
            node: node(ATTIC),
            name: name("loft"),
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: true,
            managed_by: None,
        };
        lab.push(HOME, rename);
        let relay = RelayRecord {
            name: name("relay"),
            url: "https://relay.example".into(),
            host_hints: Vec::new(),
            node: Some(node(ATTIC)),
            disabled: false,
        };
        lab.push(HOME, set_relay(relay));
        let roster = lab.roster();
        let facts = &roster.facts()[&node(ATTIC)];
        assert_eq!((facts.name.as_str(), facts.explicit_only), ("loft", true));
        assert_eq!(
            roster.policy().local_user(&name("loft"), 1000),
            Some(&name("alice"))
        );

        lab.push(HOME, RosterOp::RemoveNode { node: node(ATTIC) });
        let roster = lab.roster();
        assert_eq!(roster.policy().local_user(&name("loft"), 1000), None);
        assert_eq!(roster.relays().count(), 0);
        assert!(!roster.facts().contains_key(&node(ATTIC)));
    }

    #[test]
    fn a_change_from_a_newer_version_is_told_from_a_bad_one() {
        let lab = Lab::new();
        let from = |by| newer(by, lab.change(a_role()));
        let mut roster = lab.roster().clone();
        assert_eq!(roster.apply(&from(HOME)), Err(RosterError::Outdated));
        assert_eq!(roster.apply(&from(NOBODY)), Err(RosterError::NotAllowed));
        assert_eq!(roster, *lab.roster());
    }

    fn raw(kind: PolicyKind, called: &str, spec_json: &str) -> RosterOp {
        RosterOp::PutPolicy(Box::new(PolicyObject {
            kind,
            name: name(called),
            labels: Labels::default(),
            managed_by: None,
            spec_json: spec_json.into(),
            resolved_json: Vec::new(),
        }))
    }

    fn passive(kind: &str, called: &str, spec_json: &[u8]) -> RosterOp {
        RosterOp::PutPassive(Box::new(crate::PassiveObject {
            kind: name(kind),
            name: name(called),
            labels: Labels::default(),
            managed_by: None,
            spec_json: spec_json.into(),
        }))
    }

    #[test]
    fn an_object_without_rights_does_not_hide_what_comes_after_it() {
        let mut lab = Lab::new();
        let user = PolicySpec::User(UserSpec::default());
        lab.push(HOME, put("alice", &user));
        let grant = device("alice", "alice-phone", 30);
        let binding = lab.binding(ROOT, &grant);
        lab.push(HOME, add_key(&grant, binding));
        let alice = device_id(30);
        let phone = name("alice-phone");
        assert!(!lab.roster().policy().devices[&phone].revoked);

        let before = lab.roster().policy().clone();
        for spec in [&b"{}"[..], br#"{"later":1}"#, b"\xff not JSON"] {
            lab.push(HOME, passive("template", "web", spec));
        }
        lab.push(HOME, passive("theme", "web", b"{}"));
        assert_eq!(*lab.roster().policy(), before);
        let kinds: Vec<_> = lab
            .roster()
            .passive()
            .map(|entry| entry.object.kind.as_str())
            .collect();
        assert_eq!(kinds, ["template", "theme"]);

        lab.push(HOME, RosterOp::RevokeKey { id: alice });
        assert!(lab.roster().policy().devices[&phone].revoked);
        let gone = || RosterOp::DropPassive {
            kind: name("theme"),
            name: name("web"),
        };
        lab.push(HOME, gone());
        assert_eq!(lab.roster().passive().count(), 1);
        assert_eq!(
            lab.0.append(sign(HOME, &lab.change(gone()))),
            Err(RosterError::Unknown("theme web".into()))
        );
    }

    #[test]
    fn nobody_can_hide_a_right_among_the_objects_without() {
        for kind in PolicyKind::ALL {
            let mut lab = Lab::new();
            let change = lab.change(passive(kind.key(), "web", b"{}"));
            let result = lab.0.append(sign(HOME, &change));
            assert!(matches!(result, Err(RosterError::Policy(_))), "{kind}");
        }
        let mut lab = Lab::new();
        let change = lab.change(passive("template", "web", b"{}"));
        // An authority that is not the home cannot, and neither can a home that would not know
        // what it signs.
        assert_eq!(
            lab.0.append(sign(ROOT, &change)),
            Err(RosterError::NotAllowed)
        );
        assert_eq!(
            lab.roster().check(&change.op, NOW),
            Err(RosterError::Outdated)
        );
    }

    #[test]
    fn an_object_from_a_newer_version_does_not_stop_the_chain() {
        let mut lab = Lab::new();
        let device = device("alice", "alice-phone", 30);
        for by_a_caller in [
            raw(PolicyKind::Project, "lab", r#"{"quota":{"vms":3}}"#),
            raw(PolicyKind::User, "bob", "[]"),
        ] {
            let checked = lab.roster().check(&by_a_caller, NOW);
            assert_eq!(checked, Err(RosterError::Outdated));
            lab.push(HOME, by_a_caller);
        }
        lab.push(
            HOME,
            raw(
                PolicyKind::Group,
                "crew",
                r#"{"members":["bob"],"until":9}"#,
            ),
        );
        // Whatever refers to it is stored as well.
        lab.push(
            HOME,
            raw(
                PolicyKind::Acl,
                "crew",
                r#"{"path":"/","role":"admin","subject":{"group":"crew"}}"#,
            ),
        );

        let set_node = RosterOp::SetNode {
            node: node(ATTIC),
            name: name("attic"),
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
            managed_by: None,
        };
        let binding = lab.binding(ROOT, &device);
        for gives in [a_role(), set_node, add_key(&device, binding)] {
            let checked = lab.roster().check(&gives, NOW);
            assert_eq!(checked, Err(RosterError::Outdated), "{gives:?}");
        }
        let takes = [
            RosterOp::RevokeKey { id: device_id(BOB) },
            RosterOp::DeletePolicy {
                kind: PolicyKind::User,
                name: name("bob"),
            },
            RosterOp::DeletePolicy {
                kind: PolicyKind::Group,
                name: name("crew"),
            },
            RosterOp::DeletePolicy {
                kind: PolicyKind::Project,
                name: name("lab"),
            },
        ];
        for takes in takes {
            lab.roster().check(&takes, NOW).unwrap();
            lab.push(HOME, takes);
        }
        lab.roster().check(&a_role(), NOW).unwrap();
    }

    #[test]
    fn a_rule_that_a_newer_version_loosened_does_not_stop_the_chain() {
        let role = |spec| raw(PolicyKind::Role, "own", spec);
        let entry = |spec| raw(PolicyKind::Acl, "own", spec);
        for op in [
            role(r#"{"privileges":["self.read"]}"#),
            entry(r#"{"path":"/","role":"auditor","subject":{"user":"bob"}}"#),
        ] {
            let mut lab = Lab::new();
            let checked = lab.roster().check(&op, NOW);
            assert!(matches!(checked, Err(RosterError::Policy(_))), "{op:?}");
            let RosterOp::PutPolicy(object) = &op else {
                unreachable!()
            };
            let kind = object.kind;
            lab.push(HOME, op);
            assert!(lab.roster().policy().gives_nothing(kind, &name("own")));
            let SignerId::Device(id) = device_id(BOB) else {
                unreachable!()
            };
            let revoke = SignerId::Device(id);
            lab.push(HOME, RosterOp::RevokeKey { id: revoke });
            let roster = lab.roster();
            assert!(roster.policy().device(&id).unwrap().1.revoked);
        }
    }

    #[test]
    fn a_default_that_only_a_newer_version_allows_is_not_used() {
        let mut lab = Lab::new();
        let defaults = r#"{"defaults":{"stop":{"gracefulTimeoutSeconds":7200}}}"#;
        lab.push(HOME, raw(PolicyKind::Project, "lab", defaults));
        let roster = lab.roster();
        let (policy, lab) = (roster.policy(), name("lab"));
        assert!(policy.projects[&lab].spec.defaults.is_empty());
        let unread: Vec<_> = policy.unknown_in(PolicyKind::Project, &lab).collect();
        assert_eq!(unread, ["defaults.stop.gracefulTimeoutSeconds"]);
        for privilege in Privilege::ALL {
            assert_eq!(policy.unknown_limit(&lab, *privilege), None);
        }
    }

    #[test]
    fn the_settings_of_a_fleet_are_one_object_that_stays() {
        let mut lab = Lab::new();
        let settings = |spec: &str| raw(PolicyKind::Settings, "fleet", spec);
        let limits =
            r#"{"limits":{"vm":{"vcpus":4}},"projectLimits":{"later":{"vm":{"vcpus":2}}}}"#;
        let limits = settings(limits);
        lab.roster().check(&limits, NOW).unwrap();
        lab.push(HOME, limits);
        let of = |lab: &Lab| lab.roster().policy().fleet_settings().unwrap().spec.clone();
        assert_eq!(of(&lab).limits.vm.vcpus, Some(4));
        assert_eq!(of(&lab).project_limits[&name("later")].vm.vcpus, Some(2));

        // Only an authority or the home node writes it, and nobody lifts all limits by the way.
        let delete = RosterOp::DeletePolicy {
            kind: PolicyKind::Settings,
            name: name("fleet"),
        };
        let mut roster = lab.roster().clone();
        let result = roster.apply(&sign(HOME, &lab.change(delete)));
        assert!(matches!(result, Err(RosterError::Policy(_))), "{result:?}");
        let by_nobody = sign(NOBODY, &lab.change(settings("{}")));
        assert_eq!(roster.apply(&by_nobody), Err(RosterError::NotAllowed));

        // A project that comes back finds its limits, whoever made it.
        lab.push(HOME, raw(PolicyKind::Project, "later", "{}"));
        lab.push(
            HOME,
            RosterOp::DeletePolicy {
                kind: PolicyKind::Project,
                name: name("later"),
            },
        );
        assert_eq!(of(&lab).project_limits[&name("later")].vm.vcpus, Some(2));

        let default = r#"{"defaults":{"stop":{"gracefulTimeoutSeconds":7200}}}"#;
        lab.push(HOME, settings(default));
        assert!(of(&lab).defaults.is_empty());
        let policy = lab.roster().policy();
        let unread: Vec<_> = policy.unknown().map(|(_, _, path)| path).collect();
        assert_eq!(unread, ["defaults.stop.gracefulTimeoutSeconds"]);
        assert_eq!(
            policy.unknown_limit(&name("lab"), Privilege::VmCreate),
            None
        );
    }

    /// The home node refuses the name, so a newer version signed it.
    #[test]
    fn settings_of_another_name_may_be_limits_that_nobody_knows() {
        let mut lab = Lab::new();
        let other = raw(PolicyKind::Settings, "second", "{}");
        let checked = lab.roster().check(&other, NOW);
        assert!(
            matches!(checked, Err(RosterError::Policy(_))),
            "{checked:?}"
        );
        lab.push(HOME, other);
        let policy = lab.roster().policy();
        assert!(policy.settings.is_empty());
        let project = name(DEFAULT_PROJECT);
        assert!(policy.unknown_limit(&project, Privilege::VmExec).is_some());
        lab.push(
            HOME,
            RosterOp::DeletePolicy {
                kind: PolicyKind::Settings,
                name: name("second"),
            },
        );
        assert_eq!(lab.roster().policy().unknown().count(), 0);
    }

    /// What a version does that has fewer kinds of objects than the one that signed the change.
    #[test]
    fn a_kind_of_object_that_nobody_knows_stops_the_reader() {
        #[derive(Debug, serde::Serialize, serde::Deserialize)]
        struct Newer {
            fleet: FleetId,
            epoch: Epoch,
            seq: u64,
            prev: Blake3,
            at: UnixMillis,
            op: (u32, String, Name, Labels, Option<Name>, Vec<u8>, Vec<u8>),
            origin: Origin,
        }
        impl berth_auth::SignedPayload for Newer {
            const DOMAIN: &'static str = <Change as berth_auth::SignedPayload>::DOMAIN;
            const MAX_LEN: usize = <Change as berth_auth::SignedPayload>::MAX_LEN;
        }
        let lab = Lab::new();
        let now = lab.change(raw(PolicyKind::Settings, "fleet", "{}"));
        let of_kind = |kind: &str| {
            let object = (kind.to_owned(), name("fleet"), Labels::default());
            let newer = Newer {
                fleet: now.fleet,
                epoch: now.epoch,
                seq: now.seq,
                prev: now.prev,
                at: now.at,
                op: (
                    11,
                    object.0,
                    object.1,
                    object.2,
                    None,
                    b"{}".into(),
                    Vec::new(),
                ),
                origin: now.origin.clone(),
            };
            Signed::<Change>::from_token(&sign(HOME, &newer).to_token()).unwrap()
        };
        let known = of_kind("settings");
        assert_eq!(known.payload_bytes(), sign(HOME, &now).payload_bytes());
        let mut roster = lab.roster().clone();
        assert_eq!(roster.apply(&of_kind("quota")), Err(RosterError::Outdated));
        assert_eq!(roster, *lab.roster());
        assert_eq!(roster.apply(&known), Ok(()));
    }

    #[test]
    fn a_device_with_an_unknown_limit_approves_nothing_and_keeps_the_limit() {
        let mut lab = Lab::new();
        let laptop = device("bob", "bob-laptop", BOB);
        let mut spec = serde_json::to_value(device_spec(&laptop)).unwrap();
        spec["hours"] = serde_json::json!([9, 17]);
        lab.push(
            HOME,
            raw(PolicyKind::Device, "bob-laptop", &spec.to_string()),
        );

        let phone = device("bob", "bob-phone", 30);
        let op = add_key(&phone, lab.binding(BOB, &phone));
        let change = sign(HOME, &lab.change(op));
        let mut roster = lab.roster().clone();
        assert_eq!(roster.apply(&change), Err(RosterError::Outdated));

        // Nobody said anything about the limit when they approved the key again.
        lab.push(HOME, add_key(&laptop, lab.binding(ROOT, &laptop)));
        let policy = lab.roster().policy();
        assert!(policy.gives_nothing(PolicyKind::Device, &name("bob-laptop")));
    }

    #[test]
    fn the_origin_decides_nothing() {
        let lab = Lab::new();
        let by_authority = lab.roster().next(a_role(), NOW, Origin::Authority);
        let mut roster = lab.roster().clone();
        let result = roster.apply(&sign(NOBODY, &by_authority));
        assert_eq!(result, Err(RosterError::NotAllowed));

        // Nor does one that this version cannot read.
        let from_the_future = Origin::Local {
            node: node(HOME),
            principal_json: br#"{"robot":{}}"#.to_vec(),
        };
        let change = lab.roster().next(a_role(), NOW, from_the_future);
        assert_eq!(roster.apply(&sign(HOME, &change)), Ok(()));
    }
}
