use berth_auth::{Signed, SignedPayload, SignerId};
use berth_types::{FleetId, Millis, NodeId, UnixMillis};
use serde::{Deserialize, Serialize};

use crate::InviteGrant;

/// Longer hellos are refused, so a copy of one is soon worthless.
pub const MAX_HELLO_LIFETIME: Millis = Millis(300_000);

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
    const MAX_LEN: usize = 12 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloAudience {
    /// The relay's own URL.
    Relay(String),
    Node(NodeId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelloSigner {
    Key(SignerId),
    /// Signed with the invite's one-time key. The whole invite is here, so a relay that never heard
    /// of it can check it.
    Invite(Signed<InviteGrant>),
}
