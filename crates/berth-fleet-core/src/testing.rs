//! A fleet that is the same in every run.

use std::sync::OnceLock;

use berth_auth::{
    Creator, OwnerChain, PolicyObject, PolicySpec, PublicKey, Signed, SignedPayload, Signer as _,
    SoftwareKey, Subject, UserSpec,
};
use berth_types::{
    Arch, Blake3, Epoch, FleetId, Labels, Name, NodeId, ReservationId, UnixMillis, VmId,
};

use crate::{
    Assurance, InviteAccept, InviteGrant, InviteKind, KeyEvidence, KeyGrant, KeyOwner, NodeRecord,
    RosterOp, VmRecord,
};

/// The nodes of the fleet, by the number of their key.
pub const HOME: u8 = 1;
pub const ATTIC: u8 = 2;
pub const CELLAR: u8 = 3;
/// The key of the fleet's only authority, which is on no node.
pub const ROOT: u8 = 10;
/// The devices of the users of the fleet.
pub const ALICE: u8 = 20;
/// Alice's token.
pub const CI: u8 = 22;
/// A key that nobody has heard of.
pub const NOBODY: u8 = 99;

pub const NOW: UnixMillis = UnixMillis(1_000_000);
pub const LATER: UnixMillis = UnixMillis(2_000_000);

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

/// Deriving a public key takes milliseconds without optimization.
pub fn public(n: u8) -> PublicKey {
    static KNOWN: [OnceLock<PublicKey>; 256] = [const { OnceLock::new() }; 256];
    *KNOWN[usize::from(n)].get_or_init(|| key(n).public())
}

pub fn sign<T: SignedPayload>(by: u8, payload: &T) -> Signed<T> {
    Signed::sign(payload, &key(by)).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&public(n).digest())
}

pub fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(n.into()), [n; 10])
}

pub fn record(n: u8, called: &str) -> NodeRecord {
    NodeRecord {
        id: node(n),
        name: name(called),
        sign_key: public(n),
        transport_key: [n; 32],
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: [name("rack")].into(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: NOW,
    }
}

pub fn device(user: &str, called: &str, n: u8) -> KeyGrant {
    KeyGrant {
        name: name(called),
        key: public(n),
        owner: KeyOwner::Device { user: name(user) },
        assurance: Assurance::Hardware,
        roles_ceiling: None,
        not_after: None,
    }
}

pub fn token(user: &str, called: &str, n: u8) -> KeyGrant {
    KeyGrant {
        owner: KeyOwner::Token { user: name(user) },
        assurance: Assurance::Software,
        ..device(user, called, n)
    }
}

pub fn add_key(grant: &KeyGrant, evidence: KeyEvidence) -> RosterOp {
    RosterOp::AddKey {
        key: grant.clone(),
        evidence,
    }
}

pub fn put(called: &str, spec: &PolicySpec) -> RosterOp {
    let object = PolicyObject::new(name(called), Labels::default(), None, spec).unwrap();
    RosterOp::PutPolicy(Box::new(object))
}

pub fn put_user(called: &str) -> RosterOp {
    put(called, &PolicySpec::User(UserSpec::default()))
}

/// An invite with the one-time key `once`.
pub fn invite(fleet: FleetId, once: u8, kind: InviteKind) -> InviteGrant {
    InviteGrant {
        fleet,
        id: InviteGrant::id_of(&public(once)),
        kind,
        key: public(once),
        not_after: LATER,
    }
}

pub fn node_invite(fleet: FleetId, once: u8, record: &NodeRecord) -> InviteGrant {
    let kind = InviteKind::Node {
        labels: record.labels.clone(),
        pools: record.pools.clone(),
        explicit_only: record.explicit_only,
    };
    invite(fleet, once, kind)
}

pub fn accept_node(once: u8, record: &NodeRecord) -> InviteAccept {
    InviteAccept {
        invite: InviteGrant::id_of(&public(once)),
        name: record.name.clone(),
        sign_key: record.sign_key,
        transport_key: Some(record.transport_key),
        arch: Some(record.arch),
    }
}

pub fn vm_record(n: u8, on: u8, called: &str) -> VmRecord {
    let creator = Creator::Subject(Subject::User(name("alice")));
    VmRecord {
        vm: vm(n),
        node: node(on),
        epoch: Epoch(1),
        name: name(called),
        project: name("default"),
        spec_hash: Blake3::of(b"spec"),
        chain: OwnerChain::new(creator, vm(n), node(on)),
        reservation: ReservationId::new(NOW, [n; 10]),
        at: NOW,
    }
}
