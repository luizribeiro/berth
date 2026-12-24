use berth_auth::{Signed, SignedPayload, SignerId};
use berth_types::{FleetId, NodeId, UnixMillis};
use serde::{Deserialize, Serialize};

use crate::InviteGrant;

/// Sent first on a transport whose endpoint key is not in the roster. Admission only: every request
/// still needs its own proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHello {
    pub fleet: FleetId,
    pub endpoint: [u8; 32],
    pub audience: HelloAudience,
    pub signer: HelloSigner,
    pub exp: UnixMillis,
}

impl SignedPayload for PeerHello {
    const DOMAIN: &'static str = "berth/peer-hello/v1";
    const MAX_LEN: usize = 16 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloAudience {
    Relay(String),
    Node(NodeId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloSigner {
    Key(SignerId),
    /// The whole invite, so that a relay can check one it has never seen.
    Invite(Signed<InviteGrant>),
}
