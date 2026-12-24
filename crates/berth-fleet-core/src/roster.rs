use std::collections::{BTreeMap, BTreeSet};

use berth_auth::{
    HelloAudience, KeyDirectory, KeyRecord, PeerHello, Policy, PublicKey, Signed, SignerId,
    VerifyError,
};
use berth_types::{Blake3, FleetId, InviteId, Name, NodeId, UnixMillis};

use crate::{Change, Genesis, NodeRecord, RelayRecord};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RosterError {
    #[error(transparent)]
    Signature(#[from] VerifyError),
    #[error("the change belongs to another fleet")]
    WrongFleet,
    #[error("expected change {expected}, got {got}")]
    OutOfOrder { expected: u64, got: u64 },
    #[error("the change does not follow the current head")]
    Fork,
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
    #[error("would leave the fleet without an authority")]
    LastAuthority,
    #[error("the peer is not a member of the fleet")]
    NotAdmitted,
}

/// A peer the transport may talk to. Says nothing about what it may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admitted {
    Node(NodeId),
    Signer(SignerId),
    Invite(InviteId),
}

/// The state after a chain of verified changes.
#[derive(Clone, Debug)]
pub struct Roster {
    fleet: FleetId,
    seq: u64,
    head: Blake3,
    home: NodeId,
    authorities: BTreeMap<PublicKey, Name>,
    nodes: BTreeMap<NodeId, NodeRecord>,
    relays: BTreeMap<Name, RelayRecord>,
    keys: BTreeMap<SignerId, KeyRecord>,
    spent_invites: BTreeSet<InviteId>,
    policy: Policy,
}

impl Roster {
    pub fn genesis(_genesis: &Signed<Genesis>) -> Result<Self, RosterError> {
        todo!()
    }

    /// Checks sequence, previous digest, signer class, evidence, single use and references. On
    /// error nothing changes.
    pub fn apply(&mut self, _change: &Signed<Change>) -> Result<(), RosterError> {
        todo!()
    }

    pub fn fleet_id(&self) -> FleetId {
        self.fleet
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn head(&self) -> Blake3 {
        self.head
    }

    pub fn home(&self) -> NodeId {
        self.home
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn authorities(&self) -> &BTreeMap<PublicKey, Name> {
        &self.authorities
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeRecord> {
        self.nodes.values()
    }

    pub fn node(&self, id: &NodeId) -> Option<&NodeRecord> {
        self.nodes.get(id)
    }

    pub fn relays(&self) -> impl Iterator<Item = &RelayRecord> {
        self.relays.values()
    }

    pub fn invite_is_spent(&self, id: &InviteId) -> bool {
        self.spent_invites.contains(id)
    }

    pub fn peer(&self, transport_key: &[u8; 32]) -> Option<&NodeRecord> {
        self.nodes
            .values()
            .find(|node| &node.transport_key == transport_key)
    }

    /// Shared by relays and nodes, so both admit exactly the same peers.
    pub fn admit_hello(
        &self,
        _hello: &Signed<PeerHello>,
        _endpoint: &[u8; 32],
        _audience: &HelloAudience,
        _now: UnixMillis,
    ) -> Result<Admitted, RosterError> {
        todo!()
    }
}

impl KeyDirectory for Roster {
    fn fleet(&self) -> FleetId {
        self.fleet
    }

    fn key(&self, id: &SignerId) -> Option<KeyRecord> {
        self.keys.get(id).cloned()
    }
}
