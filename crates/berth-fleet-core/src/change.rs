use std::collections::BTreeSet;

use berth_auth::{PolicyKind, PolicyObject, Principal, PublicKey, Signed, SignedPayload, SignerId};
use berth_types::{Blake3, Epoch, FleetId, InviteId, Labels, Name, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{InviteAccept, InviteGrant, NodeRecord, RelayRecord};

/// How well a key is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Assurance {
    Software,
    Hardware,
}

/// The first link of the chain. Its digest is the fleet's id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Genesis {
    pub salt: [u8; 16],
    pub created: UnixMillis,
    pub authority: PublicKey,
    pub assurance: Assurance,
    pub home: NodeRecord,
}

impl SignedPayload for Genesis {
    const DOMAIN: &'static str = "berth/genesis/v1";
    const MAX_LEN: usize = 16 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub fleet: FleetId,
    /// Rises when an authority moves the home.
    pub epoch: Epoch,
    pub seq: u64,
    pub prev: Blake3,
    pub at: UnixMillis,
    pub op: RosterOp,
    pub origin: Origin,
}

impl SignedPayload for Change {
    const DOMAIN: &'static str = "berth/change/v1";
    const MAX_LEN: usize = 256 << 10;
}

/// A removal that needs no home node and no place in the chain. Signed by an authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub fleet: FleetId,
    pub what: Removed,
    pub at: UnixMillis,
}

impl SignedPayload for Tombstone {
    const DOMAIN: &'static str = "berth/tombstone/v1";
    const MAX_LEN: usize = 1 << 10;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Removed {
    Node(NodeId),
    Key(SignerId),
    Invite(InviteId),
}

/// Who asked for the change. Recorded for the audit; only the signature decides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Request(Vec<u8>),
    Local { node: NodeId, principal: Principal },
    Authority,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RosterOp {
    // Signed by an authority.
    AddAuthority {
        key: PublicKey,
        name: Name,
        assurance: Assurance,
    },
    RemoveAuthority {
        key: PublicKey,
    },
    TransferHome {
        node: NodeId,
    },

    // Signed by the home node, with evidence that an authority approved the key.
    AddNode {
        record: NodeRecord,
        evidence: KeyEvidence,
    },
    AddKey {
        key: KeyGrant,
        evidence: KeyEvidence,
    },

    // Signed by the home node or an authority.
    RemoveNode {
        node: NodeId,
    },
    RevokeKey {
        id: SignerId,
    },
    RevokeInvite {
        id: InviteId,
    },

    // Signed by the home node.
    SetNode {
        node: NodeId,
        name: Name,
        labels: Labels,
        pools: BTreeSet<Name>,
        explicit_only: bool,
    },
    SetRelay(RelayRecord),
    DropRelay {
        name: Name,
    },
    PutPolicy(Box<PolicyObject>),
    DeletePolicy {
        kind: PolicyKind,
        name: Name,
    },
}

/// Why the home node may add a key. Without it a compromised home node could invent members.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyEvidence {
    Invite {
        invite: Signed<InviteGrant>,
        accept: Signed<InviteAccept>,
    },
    Binding(Signed<KeyBinding>),
    /// Valid only while the home node's key is itself an authority.
    HomeAuthority,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyGrant {
    pub name: Name,
    pub key: PublicKey,
    pub owner: KeyOwner,
    pub assurance: Assurance,
    pub roles_ceiling: Option<Name>,
    pub not_after: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyOwner {
    Device { user: Name },
    Token { user: Name },
}

/// An authority's approval of one key, for keys that are declared instead of invited.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBinding {
    pub fleet: FleetId,
    pub grant: KeyGrant,
    pub not_after: Option<UnixMillis>,
}

impl SignedPayload for KeyBinding {
    const DOMAIN: &'static str = "berth/key-binding/v1";
    const MAX_LEN: usize = 4 << 10;
}
