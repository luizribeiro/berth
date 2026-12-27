use std::collections::{BTreeMap, BTreeSet};

use roost_auth::{
    AuthContext, KeyDirectory, KeyRecord, Nodes, Policy, PolicyError, PublicKey, Signed, SignerId,
    VerifyError,
};
use roost_types::{Blake3, Epoch, FleetId, InviteId, Name, NodeId, UnixMillis};

use crate::{
    Assurance, Authority, Change, Genesis, HelloAudience, HelloSigner, InviteGrant, InviteKind,
    KeyBinding, KeyGrant, MAX_HELLO_LIFETIME, NodeRecord, Origin, PeerHello, RelayRecord, Removed,
    RosterOp, Tombstone, backup_key,
    passive::PassiveEntry,
    state::{Spent, State, outdated},
};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RosterError {
    #[error(transparent)]
    Signature(#[from] VerifyError),
    /// The node keeps what it has and enforces it, but takes no more changes.
    #[error("the change needs a newer version of roost")]
    Outdated,
    #[error("the change belongs to another fleet")]
    WrongFleet,
    #[error("expected change {expected}, got {got}")]
    OutOfOrder { expected: u64, got: u64 },
    #[error("expected epoch {expected}, got {got}")]
    WrongEpoch { expected: Epoch, got: Epoch },
    #[error("the change is dated before one that it follows")]
    Backdated,
    #[error("the change does not follow the current head")]
    Fork,
    #[error("the stored chain is older than what this node had already")]
    RolledBack,
    #[error("signed by a key that may not make this change")]
    NotAllowed,
    #[error("the evidence for the key does not hold: {0}")]
    BadEvidence(&'static str),
    #[error("the invite was already used, revoked or has expired")]
    InviteSpent,
    #[error("refers to something that does not exist: {0}")]
    Unknown(String),
    #[error("already exists: {0}")]
    Exists(String),
    #[error("{0} was revoked, and a revoked key never comes back")]
    Revoked(SignerId),
    #[error("would leave the fleet without an authority")]
    LastAuthority,
    #[error("the home node cannot be removed; move the home first")]
    HomeStays,
    #[error(transparent)]
    Policy(PolicyError),
    #[error("the peer is not a member of the fleet")]
    NotAdmitted,
}

impl From<PolicyError> for RosterError {
    fn from(error: PolicyError) -> Self {
        match error {
            // The home node read it before it signed, so this node is the older one.
            PolicyError::Unreadable { .. } => Self::Outdated,
            other => Self::Policy(other),
        }
    }
}

/// What the fleet knows about a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    Member,
    /// Since when, if the home node has signed it already.
    Left(Option<UnixMillis>),
    Never,
}

/// A peer the transport may talk to. Says nothing about what it may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admitted {
    Node(NodeId),
    Signer(SignerId),
    /// May reach only `invite.accept` and `roster.get` at the home node.
    Invite(InviteId),
}

/// The state after a chain of verified changes, without everything that an authority buried.
///
/// Removals by an authority do not wait for a place in the chain, which only the home node gives.
/// They are kept next to it, so that two nodes with the same chain never disagree about the chain
/// itself, only about how much of it is still in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Roster {
    chain: State,
    buried: BTreeSet<Removed>,
    /// `chain` without `buried`.
    view: State,
}

impl Roster {
    pub fn genesis(genesis: &Signed<Genesis>) -> Result<Self, RosterError> {
        Ok(Self::new(State::genesis(genesis)?, BTreeSet::new()))
    }

    pub(crate) fn new(chain: State, buried: BTreeSet<Removed>) -> Self {
        Self {
            view: chain.without(&buried),
            chain,
            buried,
        }
    }

    /// Checks epoch, sequence, previous digest, signer class, evidence, single use and references.
    /// On error nothing changes.
    pub fn apply(&mut self, change: &Signed<Change>) -> Result<(), RosterError> {
        let by_authority = self.chain.authorities.contains_key(change.claimed_key());
        if self.home_is_gone() && !by_authority {
            return Err(RosterError::NotAllowed);
        }
        let mut next = self.chain.clone();
        next.advance(change)?;
        self.view = next.without(&self.buried);
        self.chain = next;
        Ok(())
    }

    /// Takes a removal in at once. Returns whether it is new.
    pub fn bury(&mut self, tombstone: &Signed<Tombstone>) -> Result<bool, RosterError> {
        let new = self.buried.insert(self.chain.removal(tombstone, false)?);
        if new {
            self.view = self.chain.without(&self.buried);
        }
        Ok(new)
    }

    pub(crate) fn state(&self) -> &State {
        &self.chain
    }

    /// The change that would come next, for the home node or an authority to sign. A clock that was
    /// set back does not keep the home node from signing.
    pub fn next(&self, op: RosterOp, at: UnixMillis, origin: Origin) -> Change {
        let opens = matches!(op, RosterOp::TransferHome { .. });
        Change {
            fleet: self.chain.fleet,
            epoch: Epoch(self.chain.epoch.0.saturating_add(opens.into())),
            seq: self.chain.seq + 1,
            prev: self.chain.head,
            at: if opens { at } else { at.max(self.chain.latest) },
            op,
            origin,
        }
    }

    /// Whether the home node may sign this. It refuses what a buried key approved, which no other
    /// node can do once the change is in the chain, because a chain means the same to all.
    pub fn check(&self, op: &RosterOp, at: UnixMillis) -> Result<(), RosterError> {
        // Whether a right may be given cannot be judged with half of the policy unread. Taking one
        // away is always safe. The pools of a node decide who controls it.
        let gives = matches!(
            op,
            RosterOp::PutPolicy(_) | RosterOp::AddKey { .. } | RosterOp::SetNode { .. }
        );
        if gives && self.view.policy.unknown().next().is_some() {
            return Err(RosterError::Outdated);
        }
        // What is unknown is only taken over from others.
        match op {
            RosterOp::PutPolicy(object) => {
                let spec = object.spec()?;
                (self.chain.policy).check(&object.name, &spec, &self.chain.facts)?;
            }
            RosterOp::PutPassive(object) => backup_key::check(object, self)?,
            _ => {}
        }
        match op {
            RosterOp::AddNode { .. } | RosterOp::AddKey { .. } => {
                self.view.clone().perform_as_home(op.clone(), at)
            }
            // The others may be about something that is buried, to take that into the chain.
            _ => self.chain.clone().perform_as_home(op.clone(), at),
        }
    }

    /// Everything [`roost_auth::authorize`] needs on this node.
    pub fn auth(&self, me: NodeId, now: UnixMillis) -> AuthContext<'_> {
        AuthContext {
            fleet: self.fleet_id(),
            policy: &self.view.policy,
            nodes: &self.view.facts,
            me,
            home: self.view.home,
            now,
        }
    }

    pub fn fleet_id(&self) -> FleetId {
        self.chain.fleet
    }

    /// Epoch, sequence number and digest of the last change.
    pub fn head(&self) -> (Epoch, u64, Blake3) {
        (self.chain.epoch, self.chain.seq, self.chain.head)
    }

    /// The node that signs changes. An authority may have removed it, see
    /// [`Roster::home_is_gone`].
    pub fn home(&self) -> NodeId {
        self.view.home
    }

    /// Whether an authority buried the home node and has not named another one yet.
    pub fn home_is_gone(&self) -> bool {
        self.chain.is_buried(&self.chain.home, &self.buried)
    }

    pub fn policy(&self) -> &Policy {
        &self.view.policy
    }

    pub fn authorities(&self) -> &BTreeMap<PublicKey, Authority> {
        &self.view.authorities
    }

    pub fn facts(&self) -> &Nodes {
        &self.view.facts
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeRecord> {
        self.view.nodes.values()
    }

    pub fn node(&self, id: &NodeId) -> Option<&NodeRecord> {
        self.view.nodes.get(id)
    }

    /// Whether the node is in the fleet, or was. A backup outlives the node that made it.
    pub fn membership(&self, node: &NodeId) -> Membership {
        if self.view.nodes.contains_key(node) {
            Membership::Member
        } else if let Some(at) = self.chain.former_nodes.get(node) {
            Membership::Left(Some(*at))
        } else if self.chain.nodes.contains_key(node) {
            Membership::Left(None)
        } else {
            Membership::Never
        }
    }

    /// Objects that are not about rights, also of kinds that only a newer version knows.
    pub(crate) fn passive(&self) -> impl Iterator<Item = &PassiveEntry> {
        self.view.passive.values()
    }

    pub fn relays(&self) -> impl Iterator<Item = &RelayRecord> {
        self.view.relays.values()
    }

    /// How well a device's or token's key is protected, as far as whoever added it knew.
    pub fn assurance(&self, id: &SignerId) -> Option<Assurance> {
        self.view.assurance.get(id).copied()
    }

    /// Whether a device or a token was revoked, by the chain or by an authority. `None` if the
    /// fleet has never heard of it.
    pub fn is_revoked(&self, key: &SignerId) -> Option<bool> {
        self.view.revoked(key)
    }

    /// What somebody signs to let the key in, or to change its user or its limits.
    pub fn approval(&self, grant: KeyGrant, not_after: Option<UnixMillis>) -> KeyBinding {
        KeyBinding {
            fleet: self.chain.fleet,
            after: self.chain.generation_of(&grant.id()),
            grant,
            not_after,
        }
    }

    pub fn buried(&self) -> &BTreeSet<Removed> {
        &self.buried
    }

    /// Whether the fleet still says that this is gone.
    pub fn is_removed(&self, what: &Removed) -> bool {
        self.buried.contains(what) || self.chain.burial(what).is_none()
    }

    /// Whether no clock that is about right can have dated a new change so. Everything after it gets
    /// the same date at least, and an invite that ends before that lets nobody in.
    pub fn is_postdated(&self, at: UnixMillis, now: UnixMillis) -> bool {
        at > now.max(self.chain.latest).after(roost_auth::CLOCK_SKEW)
    }

    /// What the home node still has to sign so that every node learns of the burials from the chain.
    pub fn pending_burials(&self) -> Vec<RosterOp> {
        (self.buried.iter())
            .filter_map(|removed| self.chain.burial(removed))
            .collect()
    }

    /// Checks an invite before anybody uses it.
    pub fn open_invite(
        &self,
        invite: &Signed<InviteGrant>,
        now: UnixMillis,
    ) -> Result<InviteGrant, RosterError> {
        self.view.open_invite(invite, now)
    }

    /// An invite and who joined with it. The answer to that one can get lost, so it may ask again
    /// until the invite expires, but not once it was removed.
    pub fn usable_invite(
        &self,
        invite: &Signed<InviteGrant>,
        now: UnixMillis,
    ) -> Result<(InviteGrant, Option<SignerId>), RosterError> {
        let grant = self.view.valid_invite(invite, now)?;
        let joined = match self.view.invites.get(&grant.id) {
            None => None,
            Some(Spent::By(joined)) if self.still_has(joined, now) => Some(*joined),
            Some(_) => return Err(RosterError::InviteSpent),
        };
        Ok((grant, joined))
    }

    pub fn invite_is_spent(&self, id: &InviteId) -> bool {
        self.view.invites.contains_key(id)
    }

    /// Whether the user or the role that an invite names was deleted. A later one of the same name
    /// is another.
    pub fn invite_is_void(&self, grant: &InviteGrant) -> bool {
        match &grant.kind {
            InviteKind::Node { .. } => false,
            InviteKind::Device {
                user,
                roles_ceiling,
            } => (self.view.find_named(user, roles_ceiling.as_ref())).is_err(),
        }
    }

    /// Whoever joined with the invite, even if it was removed since.
    pub fn joined_with(&self, id: &InviteId) -> Option<SignerId> {
        match self.view.invites.get(id) {
            Some(Spent::By(joined)) => Some(*joined),
            Some(Spent::Revoked) | None => None,
        }
    }

    pub fn peer(&self, transport_key: &[u8; 32]) -> Option<&NodeRecord> {
        (self.view.nodes.values()).find(|node| &node.transport_key == transport_key)
    }

    /// Shared by relays and nodes, so both admit exactly the same peers.
    pub fn admit_hello(
        &self,
        signed: &Signed<PeerHello>,
        endpoint: &[u8; 32],
        audience: &HelloAudience,
        now: UnixMillis,
    ) -> Result<Admitted, RosterError> {
        let claimed = signed.peek_unverified()?;
        let (key, admitted) = match &claimed.signer {
            // The transport key of a node is in the roster, so a node needs no hello.
            HelloSigner::Key(SignerId::Node(_)) => return Err(RosterError::NotAdmitted),
            HelloSigner::Key(id) => (self.live_key(id, now)?, Admitted::Signer(*id)),
            HelloSigner::Invite(invite) => {
                let (grant, _) = self.usable_invite(invite, now)?;
                let for_home = match audience {
                    HelloAudience::Relay(_) => true,
                    HelloAudience::Node(node) => *node == self.view.home,
                };
                if !for_home {
                    return Err(RosterError::NotAdmitted);
                }
                (grant.key, Admitted::Invite(grant.id))
            }
        };
        let hello = signed.verify(&key).map_err(outdated)?;
        if hello.fleet != self.chain.fleet {
            return Err(RosterError::WrongFleet);
        }
        if hello.endpoint != *endpoint || hello.audience != *audience {
            return Err(RosterError::NotAdmitted);
        }
        let latest = now.after(MAX_HELLO_LIFETIME).after(roost_auth::CLOCK_SKEW);
        if hello.exp <= now || hello.exp > latest {
            return Err(RosterError::Signature(VerifyError::Expired));
        }
        Ok(admitted)
    }

    /// Whether a peer that was admitted with this endpoint key would still be. Its hello may have
    /// expired since, because that only bounds how long a copy of it works.
    pub fn still_admits(&self, admitted: &Admitted, endpoint: &[u8; 32], now: UnixMillis) -> bool {
        match admitted {
            Admitted::Node(id) => self.peer(endpoint).is_some_and(|node| node.id == *id),
            Admitted::Signer(id) => self.live_key(id, now).is_ok(),
            // Whoever used the invite may still need the connection on which it did.
            Admitted::Invite(id) => match self.joined_with(id) {
                Some(joined) => self.still_has(&joined, now),
                None => !self.invite_is_spent(id),
            },
        }
    }

    fn still_has(&self, joined: &SignerId, now: UnixMillis) -> bool {
        match joined {
            SignerId::Node(node) => self.view.nodes.contains_key(node),
            key => self.live_key(key, now).is_ok(),
        }
    }

    fn live_key(&self, id: &SignerId, now: UnixMillis) -> Result<PublicKey, RosterError> {
        let record = self.key(id).ok_or(VerifyError::UnknownSigner)?;
        let owner = record.owner.as_ref();
        let lives = owner.is_some_and(|owner| self.view.policy.has_live_user(owner));
        if record.revoked || !lives {
            return Err(VerifyError::Revoked.into());
        }
        if record.not_after.is_some_and(|end| end <= now) {
            return Err(VerifyError::Expired.into());
        }
        Ok(record.key)
    }
}

impl KeyDirectory for Roster {
    fn fleet(&self) -> FleetId {
        self.chain.fleet
    }

    fn home(&self) -> NodeId {
        self.view.home
    }

    fn key(&self, id: &SignerId) -> Option<KeyRecord> {
        match id {
            SignerId::Device(id) => {
                let (name, device) = self.view.policy.device(id)?;
                Some(KeyRecord {
                    key: device.spec.public_key,
                    owner: Some(device.spec.user.clone()),
                    name: name.clone(),
                    revoked: device.revoked,
                    not_after: device.spec.expires_at,
                    roles_ceiling: device.spec.roles_ceiling.clone(),
                })
            }
            SignerId::Token(id) => {
                let (name, token) = self.view.policy.token(id)?;
                Some(KeyRecord {
                    key: token.spec.public_key,
                    owner: Some(token.spec.owner.clone()),
                    name: name.clone(),
                    revoked: token.revoked,
                    not_after: token.spec.expires_at,
                    roles_ceiling: None,
                })
            }
            SignerId::Node(id) => {
                let node = self.view.nodes.get(id)?;
                Some(KeyRecord {
                    key: node.sign_key,
                    owner: None,
                    name: node.name.clone(),
                    revoked: false,
                    not_after: None,
                    roles_ceiling: None,
                })
            }
        }
    }

    fn local_user(&self, node: &NodeId, uid: u32) -> Option<Name> {
        let node = self.view.nodes.get(node)?;
        self.view.policy.local_user(&node.name, uid).cloned()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_auth::{PolicyKind, PolicySpec, UserSpec};
    use roost_types::{DeviceId, Millis, TokenId};

    use super::*;
    use crate::{
        InviteGrant, InviteKind, KeyGrant,
        testing::{
            ALICE, ATTIC, BOB, CELLAR, CI, HOME, LATER, Lab, NOBODY, NOW, ROOT, add_key, device,
            invite, name, node, node_invite, public, put, put_user, record, role, sign, user,
        },
    };

    fn device_id(n: u8) -> SignerId {
        SignerId::Device(DeviceId::from_digest(&public(n).digest()))
    }

    fn invite_id(once: u8) -> InviteId {
        InviteGrant::id_of(&public(once))
    }

    #[test]
    fn a_burial_works_at_once_and_only_for_an_authority() {
        let mut lab = Lab::new();
        for by in [HOME, ATTIC, ALICE, NOBODY] {
            let stone = lab.tombstone(by, Removed::Node(node(ATTIC)));
            assert_eq!(lab.0.bury(stone), Err(RosterError::NotAllowed));
        }
        let elsewhere = Tombstone {
            fleet: FleetId::new([1; 16]),
            what: Removed::Node(node(ATTIC)),
            at: NOW,
        };
        let result = lab.0.bury(sign(ROOT, &elsewhere));
        assert_eq!(result, Err(RosterError::WrongFleet));

        let head = lab.roster().head();
        assert!(lab.bury(Removed::Node(node(ATTIC))));
        assert!(!lab.bury(Removed::Node(node(ATTIC))));
        assert_eq!(lab.roster().head(), head);
        assert_eq!(lab.roster().node(&node(ATTIC)), None);
        assert_eq!(lab.roster().peer(&[ATTIC; 32]), None);
        assert!(lab.roster().key(&SignerId::Node(node(ATTIC))).is_none());

        assert!(lab.bury(Removed::Key(device_id(BOB))));
        assert!(lab.roster().key(&device_id(BOB)).unwrap().revoked);
        assert!(!lab.roster().key(&device_id(ALICE)).unwrap().revoked);
    }

    #[test]
    fn a_buried_invite_takes_along_whoever_joined_with_it() {
        let mut lab = Lab::new();
        assert!(lab.bury(Removed::Invite(invite_id(40))));
        assert_eq!(lab.roster().node(&node(ATTIC)), None);
        assert!(lab.roster().node(&node(CELLAR)).is_some());
        let joined = SignerId::Node(node(ATTIC));
        assert_eq!(lab.roster().joined_with(&invite_id(40)), Some(joined));

        assert!(!lab.roster().invite_is_spent(&invite_id(42)));
        lab.bury(Removed::Invite(invite_id(42)));
        assert!(lab.roster().invite_is_spent(&invite_id(42)));
        // The chain of a home node that has not heard of it goes on, without the new node.
        let shed = record(4, "shed");
        lab.push(HOME, lab.join(&shed, 42));
        assert_eq!(lab.roster().node(&shed.id), None);
    }

    #[test]
    fn what_was_buried_first_is_dead_when_it_arrives() {
        let mut lab = Lab::new();
        let phone = device("alice", "alice-phone", 30);
        lab.bury(Removed::Key(phone.id()));
        lab.push(HOME, add_key(&phone, lab.binding(ROOT, &phone)));
        assert!(lab.roster().key(&phone.id()).unwrap().revoked);
    }

    #[test]
    fn a_burial_can_move_into_the_chain() {
        let mut lab = Lab::new();
        // Attic joined with the invite 40, and nobody used 42.
        for (removed, in_chain) in [
            (Removed::Node(node(CELLAR)), Removed::Node(node(CELLAR))),
            (Removed::Key(device_id(BOB)), Removed::Key(device_id(BOB))),
            (Removed::Invite(invite_id(40)), Removed::Node(node(ATTIC))),
            (
                Removed::Invite(invite_id(42)),
                Removed::Invite(invite_id(42)),
            ),
        ] {
            lab.bury(removed);
            let (policy, facts) = (lab.roster().policy().clone(), lab.roster().facts().clone());
            let [op] = &lab.roster().pending_burials()[..] else {
                panic!("one change for {removed:?}");
            };
            assert_eq!(op.removal(), Some(in_chain));
            lab.push(HOME, op.clone());
            assert_eq!(lab.roster().pending_burials(), []);
            assert_eq!(*lab.roster().policy(), policy);
            assert_eq!(*lab.roster().facts(), facts);
        }
        let without = Roster::new(lab.roster().state().clone(), BTreeSet::new());
        assert_eq!(without.facts(), lab.roster().facts());
        assert_eq!(without.policy(), lab.roster().policy());
    }

    #[test]
    fn a_buried_key_approves_nothing_at_the_home_node() {
        let mut lab = Lab::new();
        let phone = device("bob", "bob-phone", 30);
        let add = add_key(&phone, lab.binding(BOB, &phone));
        assert_eq!(lab.roster().check(&add, NOW), Ok(()));
        lab.bury(Removed::Key(device_id(BOB)));
        let result = lab.roster().check(&add, NOW);
        assert!(
            matches!(result, Err(RosterError::BadEvidence(_))),
            "{result:?}"
        );

        lab.bury(Removed::Node(node(CELLAR)));
        let pending = lab.roster().pending_burials();
        assert_eq!(pending.len(), 2);
        for op in pending {
            assert_eq!(lab.roster().check(&op, NOW), Ok(()));
        }
        let transfer = RosterOp::TransferHome { node: node(ATTIC) };
        let result = lab.roster().check(&transfer, NOW);
        assert_eq!(result, Err(RosterError::NotAllowed));
    }

    #[test]
    fn a_buried_home_cannot_go_on() {
        let mut lab = Lab::new();
        assert!(!lab.roster().home_is_gone());
        lab.bury(Removed::Node(node(HOME)));
        assert!(lab.roster().home_is_gone());
        assert_eq!(lab.roster().pending_burials(), []);
        let result = lab.try_push(HOME, put_user("carol"));
        assert_eq!(result, Err(RosterError::NotAllowed));
        lab.push(ROOT, RosterOp::TransferHome { node: node(ATTIC) });
        assert!(!lab.roster().home_is_gone());
        lab.push(ATTIC, put_user("carol"));
    }

    #[test]
    fn the_directory_knows_every_kind_of_key() {
        let mut lab = Lab::new();
        let user = UserSpec {
            local_uids: [(name("attic"), 1000)].into(),
            ..UserSpec::default()
        };
        lab.push(HOME, put("bob", &PolicySpec::User(user)));
        let roster = lab.roster();
        let token = SignerId::Token(TokenId::from_digest(&public(CI).digest()));
        let attic = SignerId::Node(node(ATTIC));
        for (id, n, owner) in [
            (device_id(ALICE), ALICE, Some("alice")),
            (token, CI, Some("alice")),
            (attic, ATTIC, None),
        ] {
            let record = roster.key(&id).unwrap();
            assert_eq!(record.key, public(n));
            assert_eq!(record.owner, owner.map(name));
        }
        assert!(roster.key(&device_id(CI)).is_none());
        assert_eq!(roster.local_user(&node(ATTIC), 1000), Some(name("bob")));
        assert_eq!(roster.local_user(&node(HOME), 1000), None);
        assert_eq!(KeyDirectory::home(roster), node(HOME));
        assert!(!roster.policy().contains(PolicyKind::User, &name("carol")));
    }

    fn hello(lab: &Lab, signer: HelloSigner) -> PeerHello {
        PeerHello {
            fleet: lab.fleet(),
            endpoint: [8; 32],
            audience: HelloAudience::Node(node(HOME)),
            signer,
            exp: NOW.after(Millis(60_000)),
        }
    }

    fn admit(lab: &Lab, by: u8, hello: &PeerHello) -> Result<Admitted, RosterError> {
        let me = HelloAudience::Node(node(HOME));
        lab.roster()
            .admit_hello(&sign(by, hello), &[8; 32], &me, NOW)
    }

    #[test]
    fn a_hello_admits_its_signer_on_its_own_endpoint() {
        let lab = Lab::new();
        let alice = device_id(ALICE);
        let good = hello(&lab, HelloSigner::Key(alice));
        assert_eq!(admit(&lab, ALICE, &good), Ok(Admitted::Signer(alice)));

        type Bend = fn(&mut PeerHello);
        let table: [(&str, Bend, RosterError); 6] = [
            (
                "another fleet",
                |h| h.fleet = FleetId::new([1; 16]),
                RosterError::WrongFleet,
            ),
            (
                "another endpoint",
                |h| h.endpoint = [9; 32],
                RosterError::NotAdmitted,
            ),
            (
                "another node",
                |h| h.audience = HelloAudience::Node(node(ATTIC)),
                RosterError::NotAdmitted,
            ),
            (
                "a relay",
                |h| h.audience = HelloAudience::Relay("https://relay.example".into()),
                RosterError::NotAdmitted,
            ),
            ("an old one", |h| h.exp = NOW, VerifyError::Expired.into()),
            (
                "one for years",
                |h| h.exp = NOW.after(Millis(600_000)),
                VerifyError::Expired.into(),
            ),
        ];
        for (case, bend, expected) in table {
            let mut bent = good.clone();
            bend(&mut bent);
            assert_eq!(admit(&lab, ALICE, &bent), Err(expected), "{case}");
        }
        let forged = admit(&lab, BOB, &good);
        assert_eq!(forged, Err(VerifyError::WrongKey.into()));
        let unknown = hello(&lab, HelloSigner::Key(device_id(NOBODY)));
        let unknown = admit(&lab, NOBODY, &unknown);
        assert_eq!(unknown, Err(VerifyError::UnknownSigner.into()));
        let as_node = hello(&lab, HelloSigner::Key(SignerId::Node(node(ATTIC))));
        assert_eq!(admit(&lab, ATTIC, &as_node), Err(RosterError::NotAdmitted));
    }

    #[test]
    fn a_dead_key_is_not_admitted() {
        let lab = Lab::new();
        let good = hello(&lab, HelloSigner::Key(device_id(ALICE)));

        let mut revoked = lab.clone();
        revoked.bury(Removed::Key(device_id(ALICE)));
        assert_eq!(
            admit(&revoked, ALICE, &good),
            Err(VerifyError::Revoked.into())
        );

        let mut disabled = lab.clone();
        let user = UserSpec {
            disabled: true,
            ..UserSpec::default()
        };
        disabled.push(HOME, put("alice", &PolicySpec::User(user)));
        assert_eq!(
            admit(&disabled, ALICE, &good),
            Err(VerifyError::Revoked.into())
        );

        let mut ended = lab.clone();
        let grant = KeyGrant {
            not_after: Some(NOW),
            ..device("alice", "alice-laptop", ALICE)
        };
        ended.push(HOME, add_key(&grant, lab.binding(ROOT, &grant)));
        assert_eq!(
            admit(&ended, ALICE, &good),
            Err(VerifyError::Expired.into())
        );
    }

    #[test]
    fn whoever_was_admitted_stays_so_until_the_fleet_says_otherwise() {
        let mut lab = Lab::new();
        let attic = Admitted::Node(node(ATTIC));
        let alice = Admitted::Signer(device_id(ALICE));
        let unused = Admitted::Invite(invite_id(42));
        let used = Admitted::Invite(invite_id(41));
        let still = |lab: &Lab, admitted: &Admitted, endpoint: u8| {
            lab.roster().still_admits(admitted, &[endpoint; 32], NOW)
        };
        for admitted in [&alice, &unused, &used] {
            assert!(still(&lab, admitted, 8), "{admitted:?}");
        }
        assert!(still(&lab, &attic, ATTIC));
        assert!(!still(&lab, &attic, CELLAR));
        assert!(!still(&lab, &Admitted::Signer(device_id(NOBODY)), 8));

        for (admitted, endpoint, removed) in [
            (attic, ATTIC, Removed::Node(node(ATTIC))),
            (alice, 8, Removed::Key(device_id(ALICE))),
            (unused, 8, Removed::Invite(invite_id(42))),
            (used, 8, Removed::Invite(invite_id(41))),
        ] {
            assert!(still(&lab, &admitted, endpoint), "{admitted:?}");
            lab.bury(removed);
            assert!(!still(&lab, &admitted, endpoint), "{admitted:?}");
        }
    }

    #[test]
    fn an_invite_admits_to_the_home_node_and_relays_only() {
        let lab = Lab::new();
        let grant = node_invite(lab.fleet(), 42, &record(4, "shed"));
        let invited = |by: u8, grant: &InviteGrant, audience: &HelloAudience| {
            let hello = PeerHello {
                audience: audience.clone(),
                ..hello(&lab, HelloSigner::Invite(sign(by, grant)))
            };
            let hello = sign(42, &hello);
            lab.roster().admit_hello(&hello, &[8; 32], audience, NOW)
        };
        let to_home = HelloAudience::Node(node(HOME));
        let relay = HelloAudience::Relay("https://relay.example".into());
        for audience in [&to_home, &relay] {
            let admitted = invited(ROOT, &grant, audience);
            assert_eq!(admitted, Ok(Admitted::Invite(grant.id)));
        }
        let to_attic = HelloAudience::Node(node(ATTIC));
        assert_eq!(
            invited(ROOT, &grant, &to_attic),
            Err(RosterError::NotAdmitted)
        );

        for by in [HOME, ALICE, NOBODY] {
            let result = invited(by, &grant, &to_home);
            assert!(
                matches!(result, Err(RosterError::BadEvidence(_))),
                "{result:?}"
            );
        }
        let for_alice = InviteKind::Device {
            user: user("alice"),
            roles_ceiling: None,
        };
        let for_alice = invite(lab.fleet(), 42, for_alice);
        assert!(invited(ALICE, &for_alice, &to_home).is_ok());
        assert!(invited(BOB, &for_alice, &to_home).is_err());

        let mut limited = lab.clone();
        let laptop = KeyGrant {
            roles_ceiling: Some(role("viewer")),
            ..device("alice", "alice-laptop", ALICE)
        };
        limited.push(HOME, add_key(&laptop, lab.binding(ROOT, &laptop)));
        let unlimited = hello(&lab, HelloSigner::Invite(sign(ALICE, &for_alice)));
        let result = admit(&limited, 42, &unlimited);
        assert!(
            matches!(result, Err(RosterError::BadEvidence(_))),
            "{result:?}"
        );

        let old = InviteGrant {
            not_after: NOW,
            ..grant.clone()
        };
        assert_eq!(invited(ROOT, &old, &to_home), Err(RosterError::InviteSpent));
        // The invite is public, and only its one-time key proves that the peer was meant.
        let stolen = hello(&lab, HelloSigner::Invite(sign(ROOT, &grant)));
        assert_eq!(
            admit(&lab, NOBODY, &stolen),
            Err(VerifyError::WrongKey.into())
        );
        assert!(LATER > NOW);
    }

    #[test]
    fn whoever_joined_may_ask_again_until_its_invite_ends() {
        let mut lab = Lab::new();
        let used = node_invite(lab.fleet(), 40, &record(ATTIC, "attic"));
        let again = |lab: &Lab, grant: &InviteGrant| {
            let hello = hello(lab, HelloSigner::Invite(sign(ROOT, grant)));
            admit(lab, 40, &hello)
        };
        assert_eq!(again(&lab, &used), Ok(Admitted::Invite(invite_id(40))));
        assert_eq!(
            lab.roster().open_invite(&sign(ROOT, &used), NOW),
            Err(RosterError::InviteSpent)
        );
        let late = InviteGrant {
            not_after: NOW,
            ..used.clone()
        };
        assert_eq!(again(&lab, &late), Err(RosterError::InviteSpent));
        lab.bury(Removed::Node(node(ATTIC)));
        assert_eq!(again(&lab, &used), Err(RosterError::InviteSpent));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Burials and changes come from different nodes in any order.
        #[test]
        fn the_order_of_burials_does_not_matter(
            order in Just((0..8usize).collect::<Vec<_>>()).prop_shuffle(),
        ) {
            let mut ahead = Lab::new();
            let base = ahead.clone();
            let phone = device("bob", "bob-phone", 30);
            ahead.push(HOME, ahead.join(&record(4, "shed"), 42));
            ahead.push(HOME, add_key(&phone, ahead.binding(BOB, &phone)));
            ahead.push(HOME, put_user("carol"));
            let changes = ahead.0.after(base.roster().head().1).to_vec();
            let buried = [
                Removed::Node(node(CELLAR)),
                Removed::Key(phone.id()),
                Removed::Key(device_id(BOB)),
                Removed::Invite(invite_id(42)),
                Removed::Key(SignerId::Node(node(ATTIC))),
            ];
            for removed in buried {
                ahead.bury(removed);
            }

            let mut late = base;
            let mut changes = changes.into_iter();
            for event in order {
                match buried.get(event) {
                    Some(removed) => drop(late.bury(*removed)),
                    None => late.0.append(changes.next().unwrap()).unwrap(),
                }
            }
            prop_assert_eq!(late.roster(), ahead.roster());
        }
    }
}
