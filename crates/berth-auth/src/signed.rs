use std::{fmt, marker::PhantomData, ops::Deref, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

use crate::{PublicKey, SignError, Signature, Signer};

/// A type that may be signed. The domain keeps a signature for one purpose from serving another.
pub trait SignedPayload: Serialize + DeserializeOwned {
    const DOMAIN: &'static str;
    const MAX_LEN: usize;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("the signed message is malformed")]
    Malformed,
    #[error("the signed message is too large")]
    TooLarge,
    #[error("the signature does not match")]
    BadSignature,
    #[error("signed by an unexpected key")]
    WrongKey,
    #[error("the signer is unknown")]
    UnknownSigner,
    #[error("the signer was revoked")]
    Revoked,
    #[error("the request is for another fleet")]
    WrongFleet,
    #[error("the request is for another node")]
    WrongTarget,
    #[error("the signature does not cover this request: {0}")]
    Mismatch(&'static str),
    #[error("the signature has expired")]
    Expired,
    #[error("the signature is dated in the future; check the clocks")]
    NotYetValid,
    #[error("the signature is valid for too long")]
    LifetimeTooLong,
    #[error("signed before this node started; sign the request again")]
    ProofStale,
    #[error("the request was already used")]
    Replayed,
    #[error("too many requests are pending expiry")]
    ReplayCacheFull,
}

/// Bytes, the key that claims to have signed them, and the signature.
#[derive(Clone, PartialEq, Eq)]
pub struct Signed<T> {
    bytes: Vec<u8>,
    key: PublicKey,
    sig: Signature,
    _payload: PhantomData<T>,
}

/// Proof that a payload was verified; only [`Signed::verify`] creates one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified<T>(T);

impl<T> Verified<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Verified<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Signed<T> {
    pub fn claimed_key(&self) -> &PublicKey {
        &self.key
    }

    pub fn payload_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn to_token(&self) -> String {
        todo!()
    }

    pub fn from_token(_token: &str) -> Result<Self, VerifyError> {
        todo!()
    }
}

impl<T: SignedPayload> Signed<T> {
    /// Signs `DOMAIN ‖ 0x00 ‖ postcard(payload)`.
    pub fn sign(_payload: &T, _signer: &dyn Signer) -> Result<Self, SignError> {
        todo!()
    }

    pub fn verify(&self, _key: &PublicKey) -> Result<Verified<T>, VerifyError> {
        todo!()
    }

    /// Reads the payload to find out which key to verify with. Nothing may act on the result.
    pub fn peek_unverified(&self) -> Result<T, VerifyError> {
        todo!()
    }
}

impl<T> fmt::Debug for Signed<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signed")
            .field("len", &self.bytes.len())
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl<T> fmt::Display for Signed<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_token())
    }
}

impl<T> FromStr for Signed<T> {
    type Err = VerifyError;

    fn from_str(token: &str) -> Result<Self, VerifyError> {
        Self::from_token(token)
    }
}

impl<T> Serialize for Signed<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.to_token())
        } else {
            (&self.bytes, &self.key, &self.sig).serialize(serializer)
        }
    }
}

impl<'de, T> Deserialize<'de> for Signed<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let token = String::deserialize(deserializer)?;
            Self::from_token(&token).map_err(serde::de::Error::custom)
        } else {
            let (bytes, key, sig) = Deserialize::deserialize(deserializer)?;
            Ok(Self {
                bytes,
                key,
                sig,
                _payload: PhantomData,
            })
        }
    }
}

impl<T> JsonSchema for Signed<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SignedToken".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "string", "pattern": "^[A-Za-z0-9_-]+$" })
    }
}
