use std::{collections::BTreeSet, fmt, str::FromStr};

use berth_auth::{PublicKey, Signed, SignedPayload};
use berth_types::{Arch, FleetId, InviteId, Labels, Name, ParseError, UnixMillis};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::{NodeAddr, RelayRecord};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteGrant {
    pub fleet: FleetId,
    pub id: InviteId,
    pub kind: InviteKind,
    /// The one-time key that must sign the [`InviteAccept`].
    pub key: PublicKey,
    pub not_after: UnixMillis,
}

impl SignedPayload for InviteGrant {
    const DOMAIN: &'static str = "berth/invite/v1";
    const MAX_LEN: usize = 8 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InviteKind {
    Node {
        labels: Labels,
        pools: BTreeSet<Name>,
        explicit_only: bool,
    },
    Device {
        user: Name,
        roles_ceiling: Option<Name>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteAccept {
    pub invite: InviteId,
    pub name: Name,
    pub sign_key: PublicKey,
    pub transport_key: Option<[u8; 32]>,
    pub arch: Option<Arch>,
}

impl SignedPayload for InviteAccept {
    const DOMAIN: &'static str = "berth/accept/v1";
    const MAX_LEN: usize = 4 << 10;
}

/// Never printed by `Debug`, and zeroized on drop.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize)]
#[zeroize(drop)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBytes(..)")
    }
}

/// What a new node or device needs to join: `berth-invite-<base64url>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteToken {
    pub grant: Signed<InviteGrant>,
    pub secret: SecretBytes,
    pub home: NodeAddr,
    pub relays: Vec<RelayRecord>,
}

impl InviteToken {
    pub const PREFIX: &'static str = "berth-invite-";

    pub fn to_text(&self) -> Zeroizing<String> {
        todo!()
    }
}

impl FromStr for InviteToken {
    type Err = ParseError;

    fn from_str(_text: &str) -> Result<Self, ParseError> {
        todo!()
    }
}
