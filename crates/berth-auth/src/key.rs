use std::{fmt, str::FromStr};

use berth_types::{Blake3, ParseError};
use data_encoding::BASE64URL_NOPAD;
use p256::ecdsa::SigningKey;
use rand_core::CryptoRng;
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("cannot sign: {0}")]
pub struct SignError(pub String);

macro_rules! fixed_bytes {
    ($(#[$doc:meta])* $name:ident, $schema:literal, $len:literal, $pattern:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; $len]);

        impl $name {
            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&BASE64URL_NOPAD.encode(&self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(text: &str) -> Result<Self, ParseError> {
                let bytes = BASE64URL_NOPAD
                    .decode(text.as_bytes())
                    .map_err(|_| ParseError::new(stringify!($name), "must be unpadded base64url"))?;
                Self::from_slice(&bytes)
            }
        }

        berth_types::bytes_serde!($name, $schema, $pattern, $name::from_slice);
    };
}

fixed_bytes!(
    /// A P-256 public key in compressed SEC1 form.
    PublicKey,
    "PublicKey",
    33,
    "^[A-Za-z0-9_-]{44}$"
);
fixed_bytes!(
    /// `r ‖ s` with `s` in the lower half of the group order.
    Signature,
    "Signature",
    64,
    "^[A-Za-z0-9_-]{86}$"
);

impl PublicKey {
    /// Rejects bytes that are not a point on the curve.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, ParseError> {
        const INVALID: ParseError =
            ParseError::new("PublicKey", "must be a compressed P-256 point");
        p256::PublicKey::from_sec1_bytes(bytes).map_err(|_| INVALID)?;
        bytes.try_into().map(Self).map_err(|_| INVALID)
    }

    /// The digest from which node, device and token ids are derived.
    pub fn digest(&self) -> Blake3 {
        Blake3::of(&self.0)
    }

    /// Verifies a signature over `domain ‖ 0x00 ‖ bytes`, refusing high-s forms.
    pub fn verify(&self, _domain: &str, _bytes: &[u8], _signature: &Signature) -> bool {
        todo!()
    }
}

impl Signature {
    pub fn from_slice(bytes: &[u8]) -> Result<Self, ParseError> {
        bytes
            .try_into()
            .map(Self)
            .map_err(|_| ParseError::new("Signature", "must be 64 bytes"))
    }
}

pub trait Signer: Send + Sync {
    fn public(&self) -> PublicKey;
    fn sign(&self, domain: &str, bytes: &[u8]) -> Result<Signature, SignError>;
}

/// A private key held in memory; the key material is zeroized on drop.
pub struct SoftwareKey(SigningKey);

impl SoftwareKey {
    pub fn generate(_rng: &mut impl CryptoRng) -> Self {
        todo!()
    }

    pub fn from_pem(_pkcs8: &str) -> Result<Self, ParseError> {
        todo!()
    }

    pub fn to_pem(&self) -> Result<Zeroizing<String>, SignError> {
        todo!()
    }
}

impl Signer for SoftwareKey {
    fn public(&self) -> PublicKey {
        let _ = &self.0;
        todo!()
    }

    fn sign(&self, _domain: &str, _bytes: &[u8]) -> Result<Signature, SignError> {
        todo!()
    }
}

impl fmt::Debug for SoftwareKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SoftwareKey(..)")
    }
}
