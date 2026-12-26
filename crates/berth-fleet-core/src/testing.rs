//! A fleet that is the same in every run.

use std::{collections::BTreeMap, sync::OnceLock};

use berth_auth::{
    Creator, DeviceSpec, OwnerChain, PolicyKind, PolicyObject, PolicySpec, PublicKey, Signed,
    SignedPayload, Signer as _, SoftwareKey, TokenSpec, UserSpec,
};
use berth_caps::{Cap, Limits, Offer};
use berth_types::{
    Arch, Blake3, Epoch, FleetId, GiB, Labels, MiB, Name, NodeId, ObjectId, ReservationId,
    UniqueName, UnixMillis, VmId,
};
use serde::{Deserialize, Serialize};

use crate::{
    AdvertFacts, Assurance, Capacity, ChainStore, Change, Genesis, InviteAccept, InviteGrant,
    InviteKind, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, NodeAdvert, NodeRecord, Origin,
    PoolFacts, Removed, Roster, RosterError, RosterOp, Tombstone, VmRecord,
};

/// The nodes of the fleet, by the number of their key.
pub const HOME: u8 = 1;
pub const ATTIC: u8 = 2;
pub const CELLAR: u8 = 3;
/// The key of the fleet's only authority, which is on no node.
pub const ROOT: u8 = 10;
/// The devices of the users of the fleet.
pub const ALICE: u8 = 20;
pub const BOB: u8 = 21;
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

/// A change with a field that only a later version knows.
#[derive(Serialize, Deserialize)]
struct Newer(Change, u8);

impl SignedPayload for Newer {
    const DOMAIN: &'static str = Change::DOMAIN;
    const MAX_LEN: usize = Change::MAX_LEN;
}

pub fn newer(by: u8, change: Change) -> Signed<Change> {
    Signed::from_token(&sign(by, &Newer(change, 1)).to_token()).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&public(n).digest())
}

/// Of a backend that can do everything.
pub fn offer() -> Offer {
    Offer {
        backend: "test".parse().unwrap(),
        arch: Arch::X86_64,
        caps: Cap::ALL.iter().copied().collect(),
        lacking: [].into(),
        conflicts: Vec::new(),
        limits: Limits {
            max_vcpus: 64,
            max_memory: MiB(1 << 20),
            max_disks: 16,
            max_nics: 1,
        },
        cpu_models: ["EPYC-v4".to_owned()].into(),
        nested_cpu_models: [].into(),
        blocked: Vec::new(),
    }
}

pub fn capacity(vcpus: u32, memory: u64, disk: u64) -> Capacity {
    Capacity {
        vcpus,
        memory: MiB(memory),
        disk: GiB(disk),
    }
}

/// The default pool with this much free space.
pub fn pool(free: u64) -> BTreeMap<Name, PoolFacts> {
    let free = GiB(free);
    [(Name::default_storage(), PoolFacts { free })].into()
}

/// Of a node without VMs.
pub fn facts() -> AdvertFacts {
    AdvertFacts {
        version: "0.1.0".into(),
        capacity: capacity(8, 8192, 100),
        free: capacity(8, 8192, 100),
        storage: pool(100),
        offers: vec![offer()],
        ..AdvertFacts::default()
    }
}

pub fn advert(of: u8, facts: &AdvertFacts) -> NodeAdvert {
    NodeAdvert {
        fleet: Lab::new().fleet(),
        seq: 1,
        node: node(of),
        at: NOW,
        facts_json: facts.to_json(),
    }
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

/// A user of the [`Lab`], or somebody whom no fleet has.
pub fn user(called: &str) -> UniqueName {
    let name = name(called);
    let known = Lab::new().roster().policy().unique(PolicyKind::User, &name);
    known.unwrap_or(UniqueName {
        name,
        id: ObjectId::DRAFT,
    })
}

/// A role that every fleet has.
pub fn role(called: &str) -> UniqueName {
    Lab::new().role(called)
}

pub fn device(user: &str, called: &str, n: u8) -> KeyGrant {
    device_of(self::user(user), called, n)
}

pub fn device_of(user: UniqueName, called: &str, n: u8) -> KeyGrant {
    KeyGrant {
        name: name(called),
        key: public(n),
        owner: KeyOwner::Device { user },
        assurance: Assurance::Hardware,
        roles_ceiling: None,
        not_after: None,
    }
}

pub fn token(user: &str, called: &str, n: u8) -> KeyGrant {
    token_of(self::user(user), called, n)
}

pub fn token_of(user: UniqueName, called: &str, n: u8) -> KeyGrant {
    KeyGrant {
        owner: KeyOwner::Token { user: user.clone() },
        assurance: Assurance::Software,
        ..device_of(user, called, n)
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

pub fn device_spec(grant: &KeyGrant) -> DeviceSpec {
    DeviceSpec {
        user: grant.owner.user().name.clone(),
        public_key: grant.key,
        roles_ceiling: grant.roles_ceiling.as_ref().map(|role| role.name.clone()),
        expires_at: grant.not_after,
    }
}

pub fn token_spec(grant: &KeyGrant) -> TokenSpec {
    TokenSpec {
        owner: grant.owner.user().name.clone(),
        public_key: grant.key,
        roles: Vec::new(),
        expires_at: grant.not_after,
    }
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
    let creator = Creator::User(user("alice"));
    VmRecord {
        fleet: Lab::new().fleet(),
        vm: vm(n),
        node: node(on),
        epoch: Epoch(1),
        name: name(called),
        project: Lab::new().project("default"),
        spec_hash: Blake3::of(b"spec"),
        chain: OwnerChain::new(creator, vm(n), node(on)),
        reservation: ReservationId::new(NOW, [n; 10]),
        at: NOW,
        hand_overs: Vec::new(),
    }
}

/// The nodes `home`, `attic` and `cellar`, which joined by invites 40 and 41, and the users alice
/// and bob with a device each. Alice also has a token.
#[derive(Clone, Debug)]
pub struct Lab(pub ChainStore);

impl Lab {
    pub fn new() -> Self {
        static BUILT: OnceLock<ChainStore> = OnceLock::new();
        Self(BUILT.get_or_init(Self::build).clone())
    }

    fn build() -> ChainStore {
        let genesis = Genesis {
            salt: [5; 16],
            created: NOW,
            authority: public(ROOT),
            assurance: Assurance::Hardware,
            home: record(HOME, "home"),
        };
        let mut lab = Self(ChainStore::new(sign(ROOT, &genesis)).unwrap());
        for (n, called, once) in [(ATTIC, "attic", 40), (CELLAR, "cellar", 41)] {
            let op = lab.join(&record(n, called), once);
            lab.push(HOME, op);
        }
        lab.push(HOME, put_user("alice"));
        lab.push(HOME, put_user("bob"));
        for grant in [
            device_of(lab.user("alice"), "alice-laptop", ALICE),
            device_of(lab.user("bob"), "bob-laptop", BOB),
            token_of(lab.user("alice"), "ci", CI),
        ] {
            let op = add_key(&grant, lab.binding(ROOT, &grant));
            lab.push(HOME, op);
        }
        lab.0
    }

    pub fn roster(&self) -> &Roster {
        self.0.roster()
    }

    pub fn fleet(&self) -> FleetId {
        self.roster().fleet_id()
    }

    fn unique(&self, kind: PolicyKind, called: &str) -> UniqueName {
        self.roster().policy().unique(kind, &name(called)).unwrap()
    }

    /// Whoever has the name now.
    pub fn user(&self, called: &str) -> UniqueName {
        self.unique(PolicyKind::User, called)
    }

    pub fn role(&self, called: &str) -> UniqueName {
        self.unique(PolicyKind::Role, called)
    }

    pub fn project(&self, called: &str) -> UniqueName {
        self.unique(PolicyKind::Project, called)
    }

    /// Adds a node that accepted an invite of the authority.
    pub fn join(&self, record: &NodeRecord, once: u8) -> RosterOp {
        let grant = node_invite(self.fleet(), once, record);
        RosterOp::AddNode {
            record: record.clone(),
            evidence: KeyEvidence::Invite {
                invite: sign(ROOT, &grant),
                accept: sign(once, &accept_node(once, record)),
            },
        }
    }

    pub fn binding(&self, by: u8, grant: &KeyGrant) -> KeyEvidence {
        let binding = KeyBinding {
            fleet: self.fleet(),
            grant: grant.clone(),
            not_after: None,
        };
        KeyEvidence::Binding(sign(by, &binding))
    }

    pub fn change(&self, op: RosterOp) -> Change {
        self.roster().next(op, NOW, Origin::Authority)
    }

    pub fn try_push(&mut self, by: u8, op: RosterOp) -> Result<(), RosterError> {
        let change = sign(by, &self.change(op));
        self.0.append(change)
    }

    pub fn push(&mut self, by: u8, op: RosterOp) {
        self.try_push(by, op).unwrap();
    }

    pub fn tombstone(&self, by: u8, what: Removed) -> Signed<Tombstone> {
        let fleet = self.fleet();
        sign(
            by,
            &Tombstone {
                fleet,
                what,
                at: NOW,
            },
        )
    }

    pub fn bury(&mut self, what: Removed) -> bool {
        self.0.bury(self.tombstone(ROOT, what)).unwrap()
    }
}
