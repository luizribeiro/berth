use std::{collections::BTreeSet, fmt, str::FromStr};

use data_encoding::BASE64URL_NOPAD;
use roost_auth::{PublicKey, Signed, SignedPayload};
use roost_types::{Arch, FleetId, InviteId, Labels, Name, ParseError, UniqueName, UnixMillis};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::{NodeAddr, RelayRecord};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteGrant {
    pub fleet: FleetId,
    /// From the digest of `key`, so two invites never share an id.
    pub id: InviteId,
    pub kind: InviteKind,
    /// The one-time key that must sign the [`InviteAccept`].
    pub key: PublicKey,
    pub not_after: UnixMillis,
}

impl InviteGrant {
    pub fn id_of(key: &PublicKey) -> InviteId {
        InviteId::from_digest(&key.digest())
    }
}

impl SignedPayload for InviteGrant {
    const DOMAIN: &'static str = "roost/invite/v2";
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
        user: UniqueName,
        roles_ceiling: Option<UniqueName>,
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
    const DOMAIN: &'static str = "roost/accept/v1";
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

/// What a new node or device needs to join: `roost-invite-<base64url>`. Whoever reads it can have
/// another version of roost than who made it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteToken {
    pub grant: Signed<InviteGrant>,
    pub secret: SecretBytes,
    pub home: NodeAddr,
    pub relays: Vec<RelayRecord>,
}

impl InviteToken {
    pub const PREFIX: &'static str = "roost-invite-";
    const MAX_LEN: usize = 32 << 10;
    /// The first byte, raised with every change of the fields.
    const VERSION: u8 = 1;

    /// Whoever has this text can join.
    pub fn to_text(&self) -> Zeroizing<String> {
        // Serializing into a vector has no way to fail.
        let bytes = postcard::to_stdvec(&(Self::VERSION, self)).unwrap_or_default();
        let bytes = Zeroizing::new(bytes);
        let mut text = Zeroizing::new(Self::PREFIX.to_owned());
        BASE64URL_NOPAD.encode_append(&bytes, &mut text);
        text
    }
}

impl FromStr for InviteToken {
    type Err = ParseError;

    /// Reads the token without checking the invite's signature, which only a fleet member can do.
    fn from_str(text: &str) -> Result<Self, ParseError> {
        const KIND: &str = "InviteToken";
        let body = (text.trim().strip_prefix(Self::PREFIX))
            .ok_or(ParseError::new(KIND, "must start with roost-invite-"))?;
        if body.len() > Self::MAX_LEN.div_ceil(3) * 4 {
            return Err(ParseError::new(KIND, "is too long"));
        }
        let bytes = (BASE64URL_NOPAD.decode(body.as_bytes()).map(Zeroizing::new))
            .map_err(|_| ParseError::new(KIND, "is damaged; copy the whole text"))?;
        if bytes
            .first()
            .is_some_and(|version| *version != Self::VERSION)
        {
            return Err(ParseError::new(
                KIND,
                "is from another version of roost, or damaged; update roost on both machines, or \
                 copy the whole text",
            ));
        }
        match postcard::take_from_bytes(&bytes) {
            Ok(((Self::VERSION, token), [])) => Ok(token),
            _ => Err(ParseError::new(KIND, "is damaged; copy the whole text")),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_forms::{Sample, forms};

    use super::*;
    use crate::testing::{HOME, ROOT, node, node_invite, record, sign};

    fn token() -> InviteToken {
        InviteToken {
            grant: sign(
                ROOT,
                &node_invite(FleetId::new([7; 16]), 42, &record(4, "shed")),
            ),
            secret: SecretBytes::new(vec![0xab; 32]),
            home: NodeAddr {
                node: node(HOME),
                transport_key: [HOME; 32],
                direct: vec!["192.0.2.1:4433".parse().unwrap()],
                relays: Vec::new(),
            },
            relays: Vec::new(),
        }
    }

    #[test]
    fn an_invite_survives_being_copied_as_text() {
        let text = token().to_text();
        assert!(text.starts_with(InviteToken::PREFIX));
        assert_eq!(text.parse::<InviteToken>().unwrap(), token());
        assert_eq!(
            format!("  {}\n", *text).parse::<InviteToken>().unwrap(),
            token()
        );

        let cut = &text[..text.len() - 5];
        let doubled = format!("{}AAAA", *text);
        let long = format!("{}{}", InviteToken::PREFIX, "A".repeat(60_000));
        for bad in ["", "roost-invite-", "invite", cut, &doubled, &long] {
            bad.parse::<InviteToken>().unwrap_err();
        }
    }

    #[test]
    fn an_invite_of_another_version_says_so() {
        let text = token().to_text();
        let body = &text[InviteToken::PREFIX.len()..];
        let mut bytes = BASE64URL_NOPAD.decode(body.as_bytes()).unwrap();
        bytes[0] += 1;
        let later = format!("{}{}", InviteToken::PREFIX, BASE64URL_NOPAD.encode(&bytes));
        let error = later.parse::<InviteToken>().unwrap_err().to_string();
        assert!(error.contains("another version of roost"), "{error}");

        let samples = [Sample::new("node", serde_json::json!(*text))];
        forms!("invite-token").check(&samples, |sample| {
            let text = sample.value.as_str().unwrap_or_default();
            let token: InviteToken = text.parse().map_err(|error| format!("{error}"))?;
            Ok(serde_json::json!(*token.to_text()))
        });
    }

    #[test]
    fn the_secret_is_not_printed() {
        let printed = format!("{:?}", token());
        assert!(printed.contains("SecretBytes(..)"));
        assert!(!printed.contains("171"), "{printed}");
    }

    proptest! {
        #[test]
        fn no_text_makes_the_parser_panic(
            bytes in prop::collection::vec(any::<u8>(), 0..300),
            text in ".{0,100}",
        ) {
            let _ = text.parse::<InviteToken>();
            let encoded = BASE64URL_NOPAD.encode(&bytes);
            let _ = format!("{}{encoded}", InviteToken::PREFIX).parse::<InviteToken>();
        }

        #[test]
        fn no_changed_byte_makes_the_parser_panic(at: prop::sample::Index, to: u8) {
            let text = token().to_text();
            let body = &text[InviteToken::PREFIX.len()..];
            let mut bytes = BASE64URL_NOPAD.decode(body.as_bytes()).unwrap();
            let at = at.index(bytes.len());
            bytes[at] = to;
            let encoded = BASE64URL_NOPAD.encode(&bytes);
            let _ = format!("{}{encoded}", InviteToken::PREFIX).parse::<InviteToken>();
        }
    }
}
