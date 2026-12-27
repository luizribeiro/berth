//! A signed fleet that a test changes as it goes. Tests of other crates include this file by path.
#![allow(dead_code, clippy::unwrap_used)]

use std::{
    sync::{Arc, Mutex, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use roost_auth::{
    PolicyKind, PolicyObject, PolicySpec, Signed, Signer as _, SignerId, SoftwareKey, UserSpec,
};
use roost_fleet_core::{
    Assurance, ChainStore, Genesis, HelloAudience, HelloSigner, InviteGrant, InviteKind,
    KeyBinding, KeyEvidence, KeyGrant, KeyOwner, NodeAddr, NodeRecord, Origin, PeerHello,
    RelayRecord, Removed, Roster, RosterOp, Tombstone,
};
use roost_transport::{HelloSource, RosterAdmission};
use roost_types::{
    Arch, DeviceId, FleetId, Generation, Labels, Millis, Name, NodeId, UniqueName, UnixMillis,
};

/// Has the only authority. It is on no node.
const ROOT: u8 = 10;
pub const HOUR: Millis = Millis(3_600_000);

pub fn now() -> UnixMillis {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    UnixMillis(since.as_millis().try_into().unwrap())
}

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&key(n).public().digest())
}

pub fn device(n: u8) -> SignerId {
    SignerId::Device(DeviceId::from_digest(&key(n).public().digest()))
}

fn record(n: u8, transport_key: [u8; 32]) -> NodeRecord {
    NodeRecord {
        id: node(n),
        name: name(&format!("node-{n}")),
        sign_key: key(n).public(),
        transport_key,
        arch: Arch::X86_64,
        labels: Labels::default(),
        pools: [].into(),
        explicit_only: false,
        addrs: Vec::new(),
        joined: now(),
    }
}

type Admission<R, C> = Arc<RosterAdmission<R, C>>;

/// Nodes and devices are known by the number of their signing key.
pub struct Fleet {
    chain: Mutex<ChainStore>,
    roster: Arc<RwLock<Arc<Roster>>>,
    home: u8,
}

impl Fleet {
    pub fn new(home: u8, transport_key: [u8; 32]) -> Self {
        let genesis = Genesis {
            salt: [home; 16],
            created: now(),
            authority: key(ROOT).public(),
            assurance: Assurance::Software,
            home: record(home, transport_key),
        };
        let chain = ChainStore::new(Signed::sign(&genesis, &key(ROOT)).unwrap()).unwrap();
        let roster = Arc::new(RwLock::new(Arc::new(chain.roster().clone())));
        let fleet = Self {
            chain: Mutex::new(chain),
            roster,
            home,
        };
        let user = PolicySpec::User(UserSpec::default());
        let user = PolicyObject::new(name("alice"), Labels::default(), None, &user).unwrap();
        fleet.push(RosterOp::PutPolicy(Box::new(user)));
        fleet
    }

    pub fn id(&self) -> FleetId {
        self.roster().fleet_id()
    }

    pub fn chain(&self) -> ChainStore {
        self.chain.lock().unwrap().clone()
    }

    pub fn roster(&self) -> Arc<Roster> {
        self.roster.read().unwrap().clone()
    }

    /// What a node of this fleet asks. It hears of every change at once.
    pub fn admission(&self) -> Admission<impl Fn() -> Arc<Roster> + use<>, fn() -> UnixMillis> {
        self.admission_by(now as fn() -> UnixMillis)
    }

    /// The same by another clock.
    pub fn admission_by<C>(&self, clock: C) -> Admission<impl Fn() -> Arc<Roster> + use<C>, C>
    where
        C: Fn() -> UnixMillis + Send + Sync,
    {
        let roster = self.roster.clone();
        let roster = move || roster.read().unwrap().clone();
        Arc::new(RosterAdmission::new(roster, clock))
    }

    /// The same fleet, which from now on hears of other changes.
    pub fn fork(&self) -> Self {
        Self {
            chain: Mutex::new(self.chain()),
            roster: Arc::new(RwLock::new(self.roster())),
            home: self.home,
        }
    }

    fn change<T>(&self, change: impl FnOnce(&mut ChainStore) -> T) -> T {
        let mut chain = self.chain.lock().unwrap();
        let result = change(&mut chain);
        *self.roster.write().unwrap() = Arc::new(chain.roster().clone());
        result
    }

    pub fn push(&self, op: RosterOp) {
        self.change(|chain| {
            let change = chain.roster().next(op, now(), Origin::Authority);
            let change = Signed::sign(&change, &key(self.home)).unwrap();
            chain.append(change).unwrap();
        });
    }

    pub fn bury(&self, what: Removed) {
        let fleet = self.id();
        let at = now();
        let tombstone = Signed::sign(&Tombstone { fleet, what, at }, &key(ROOT)).unwrap();
        assert!(self.change(|chain| chain.bury(tombstone).unwrap()));
    }

    /// `once` is the key of the invite by which the node joins.
    pub fn add_node(&self, n: u8, transport_key: [u8; 32], once: u8) {
        let record = record(n, transport_key);
        let kind = InviteKind::Node {
            labels: Labels::default(),
            pools: [].into(),
            explicit_only: false,
        };
        let accept = roost_fleet_core::InviteAccept {
            invite: InviteGrant::id_of(&key(once).public()),
            name: record.name.clone(),
            sign_key: record.sign_key,
            transport_key: Some(transport_key),
            arch: Some(record.arch),
        };
        let evidence = KeyEvidence::Invite {
            invite: self.invite(once, kind, ROOT, HOUR),
            accept: Signed::sign(&accept, &key(once)).unwrap(),
        };
        self.push(RosterOp::AddNode { record, evidence });
    }

    pub fn alice(&self) -> UniqueName {
        let roster = self.roster();
        let alice = roster.policy().unique(PolicyKind::User, &name("alice"));
        alice.unwrap()
    }

    /// A device of alice.
    pub fn add_device(&self, n: u8) {
        let grant = KeyGrant {
            name: name(&format!("device-{n}")),
            key: key(n).public(),
            owner: KeyOwner::Device { user: self.alice() },
            assurance: Assurance::Software,
            roles_ceiling: None,
            not_after: None,
        };
        let binding = KeyBinding {
            fleet: self.id(),
            grant: grant.clone(),
            after: Generation(0),
            not_after: None,
        };
        let evidence = KeyEvidence::Binding(Signed::sign(&binding, &key(ROOT)).unwrap());
        self.push(RosterOp::AddKey {
            key: grant,
            evidence,
        });
    }

    pub fn invite(
        &self,
        once: u8,
        kind: InviteKind,
        by: u8,
        lifetime: Millis,
    ) -> Signed<InviteGrant> {
        let grant = InviteGrant {
            fleet: self.id(),
            id: InviteGrant::id_of(&key(once).public()),
            kind,
            key: key(once).public(),
            not_after: now().after(lifetime),
        };
        Signed::sign(&grant, &key(by)).unwrap()
    }

    /// Introduces an endpoint with an invite for another device of alice.
    pub fn invited(&self, once: u8, lifetime: Millis) -> Hello {
        let kind = InviteKind::Device {
            user: self.alice(),
            roles_ceiling: None,
        };
        let invite = self.invite(once, kind, ROOT, lifetime);
        self.hello(once, HelloSigner::Invite(invite))
    }

    pub fn device(&self, n: u8) -> Hello {
        self.hello(n, HelloSigner::Key(device(n)))
    }

    pub fn hello(&self, n: u8, signer: HelloSigner) -> Hello {
        Hello {
            fleet: self.id(),
            key: n,
            signer,
            clock: 0,
            audience: None,
        }
    }
}

/// Signs as a client would, or almost.
#[derive(Clone)]
pub struct Hello {
    pub fleet: FleetId,
    pub key: u8,
    pub signer: HelloSigner,
    /// How many milliseconds the client's clock is ahead.
    pub clock: i64,
    /// Named instead of the one that was asked for.
    pub audience: Option<HelloAudience>,
}

impl HelloSource for Hello {
    fn hello(&self, endpoint: &[u8; 32], audience: HelloAudience) -> Option<Signed<PeerHello>> {
        let here = UnixMillis(now().0.saturating_add_signed(self.clock));
        let hello = PeerHello {
            fleet: self.fleet,
            endpoint: *endpoint,
            audience: self.audience.clone().unwrap_or(audience),
            signer: self.signer.clone(),
            exp: here.after(Millis(60_000)),
        };
        Some(Signed::sign(&hello, &key(self.key)).unwrap())
    }
}

pub fn relay(called: &str, url: &str) -> RelayRecord {
    RelayRecord {
        name: name(called),
        url: url.into(),
        host_hints: Vec::new(),
        node: None,
        disabled: false,
    }
}

pub fn addr(n: u8, transport_key: [u8; 32], relays: &[RelayRecord]) -> NodeAddr {
    NodeAddr {
        node: node(n),
        transport_key,
        direct: Vec::new(),
        relays: relays.to_vec(),
    }
}
