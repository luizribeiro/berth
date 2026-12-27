use std::{collections::BTreeSet, fmt};

use roost_auth::{PolicyKind, PolicyObject, Principal, PublicKey, Signed, SignedPayload, SignerId};
use roost_types::{
    Blake3, DeviceId, Epoch, FleetId, Generation, InviteId, Labels, Manager, Name, NodeId, TokenId,
    UniqueName, UnixMillis,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{InviteAccept, InviteGrant, NodeRecord, RelayRecord};

/// How well a key is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Assurance {
    /// A file that whoever reads the disk can copy.
    Software,
    /// The key cannot leave a chip.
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
    const DOMAIN: &'static str = "roost/genesis/v1";
    const MAX_LEN: usize = 16 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub fleet: FleetId,
    /// Rises when an authority moves the home, so what an evicted home signs later is behind.
    pub epoch: Epoch,
    pub seq: u64,
    pub prev: Blake3,
    pub at: UnixMillis,
    pub op: RosterOp,
    pub origin: Origin,
}

impl SignedPayload for Change {
    const DOMAIN: &'static str = "roost/change/v3";
    const MAX_LEN: usize = 256 << 10;
}

/// Who asked for the change. Recorded for the audit; only the signature decides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// The signed proof of the request, as its token.
    Request(Vec<u8>),
    Local {
        node: NodeId,
        /// A [`Principal`] as JSON. The chain is read from its beginning for ever, and that type
        /// changes with the API.
        principal_json: Vec<u8>,
    },
    Authority,
}

impl Origin {
    pub fn local(node: NodeId, principal: &Principal) -> serde_json::Result<Self> {
        Ok(Self::Local {
            node,
            principal_json: serde_json::to_vec(principal)?,
        })
    }
}

/// New variants go at the end, because the position of a variant is what is signed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RosterOp {
    // Signed by an authority.
    AddAuthority {
        key: PublicKey,
        name: Name,
        assurance: Assurance,
    },
    /// Take what the authority buried into the chain first: nodes that have not heard of it will
    /// not believe the authority afterwards.
    RemoveAuthority {
        key: PublicKey,
    },
    /// Opens a new epoch. It may follow any earlier change; everything after that one is dropped.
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
        managed_by: Option<Manager>,
    },
    SetRelay {
        relay: RelayRecord,
        managed_by: Option<Manager>,
    },
    DropRelay {
        name: Name,
    },
    PutPolicy(Box<PolicyObject>),
    DeletePolicy {
        kind: PolicyKind,
        name: Name,
    },
    PutPassive(Box<PassiveObject>),
    DropPassive {
        kind: Name,
        name: Name,
    },
}

/// An object that gives and takes no rights. A version that does not know the kind goes on without
/// it, so a kind may only be added here if missing it never lets anybody do more. Everything else
/// is a [`PolicyKind`], and a version that does not know that one stops.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassiveObject {
    pub kind: Name,
    pub name: Name,
    pub labels: Labels,
    pub managed_by: Option<Manager>,
    /// Exact JSON bytes, for the same reason as in [`PolicyObject`].
    pub spec_json: Vec<u8>,
}

impl PassiveObject {
    /// A right in this form would be skipped by whoever has to enforce it.
    pub(crate) fn is_a_right(&self) -> bool {
        self.kind.as_str().parse::<PolicyKind>().is_ok()
    }
}

impl RosterOp {
    /// What the change removes for good. Whoever drops the change should bury this, or the key that
    /// it removed works again.
    pub fn removal(&self) -> Option<Removed> {
        match self {
            Self::RemoveNode { node } => Some(Removed::Node(*node)),
            Self::RevokeKey { id } => Some(Removed::Key(*id)),
            Self::RevokeInvite { id } => Some(Removed::Invite(*id)),
            _ => None,
        }
    }
}

/// A removal that needs no home node and has no place in the chain. Signed by an authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub fleet: FleetId,
    pub what: Removed,
    pub at: UnixMillis,
}

impl SignedPayload for Tombstone {
    const DOMAIN: &'static str = "roost/tombstone/v1";
    const MAX_LEN: usize = 1 << 10;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Removed {
    Node(NodeId),
    Key(SignerId),
    /// Also removes whatever joined with the invite.
    Invite(InviteId),
}

impl fmt::Display for Removed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Node(id) => id.fmt(f),
            Self::Key(id) => id.fmt(f),
            Self::Invite(id) => id.fmt(f),
        }
    }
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
    /// Only for a device. What a token may do is in its own roles.
    pub roles_ceiling: Option<UniqueName>,
    pub not_after: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyOwner {
    Device { user: UniqueName },
    Token { user: UniqueName },
}

impl KeyOwner {
    pub fn user(&self) -> &UniqueName {
        match self {
            Self::Device { user } | Self::Token { user } => user,
        }
    }
}

impl KeyGrant {
    pub fn id(&self) -> SignerId {
        let digest = self.key.digest();
        match self.owner {
            KeyOwner::Device { .. } => SignerId::Device(DeviceId::from_digest(&digest)),
            KeyOwner::Token { .. } => SignerId::Token(TokenId::from_digest(&digest)),
        }
    }
}

/// An approval of one key, for keys that are declared instead of invited. Signed by an authority, or
/// by a device of the same user. [`Roster::approval`](crate::Roster::approval) makes one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBinding {
    pub fleet: FleetId,
    pub grant: KeyGrant,
    /// Which state of the key this follows, as its generation in the fleet. 0 for a key that the
    /// fleet does not have. After any change of the key the approval is void. Whoever kept it, such
    /// as the home node, would otherwise bring back limits that were tightened since.
    pub after: Generation,
    /// Until when the key may be added. The key itself ends with [`KeyGrant::not_after`].
    pub not_after: Option<UnixMillis>,
}

impl SignedPayload for KeyBinding {
    const DOMAIN: &'static str = "roost/key-binding/v3";
    const MAX_LEN: usize = 4 << 10;
}
