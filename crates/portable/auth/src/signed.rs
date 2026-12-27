use std::{fmt, marker::PhantomData, ops::Deref, str::FromStr};

use berth_types::Blake3;
use data_encoding::BASE64URL_NOPAD;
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
    /// The signature holds, so the signer probably runs a newer version.
    #[error("the signed message cannot be read by this version of berth")]
    Undecodable,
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
    /// The replay cache is empty after a restart, so it cannot tell whether this was used before.
    #[error("signed before this node started; sign the request again")]
    ProofStale,
    #[error("the signer cannot speak for this caller")]
    NotItsChannel,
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
    /// The key that claims to have signed. Only [`Signed::verify`] shows that it did.
    pub fn claimed_key(&self) -> &PublicKey {
        &self.key
    }

    pub fn payload_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn to_token(&self) -> String {
        // Serializing byte arrays into a vector has no way to fail.
        let bytes = postcard::to_stdvec(&(&self.bytes, &self.key, &self.sig)).unwrap_or_default();
        BASE64URL_NOPAD.encode(&bytes)
    }
}

impl<T: SignedPayload> Signed<T> {
    /// The length of the longest token that could be valid.
    const MAX_TOKEN_LEN: usize = (T::MAX_LEN + 128).div_ceil(3) * 4;

    /// Signs `DOMAIN ‖ 0x00 ‖ postcard(payload)`.
    pub fn sign(payload: &T, signer: &dyn Signer) -> Result<Self, SignError> {
        let bytes = postcard::to_stdvec(payload).map_err(|error| SignError(error.to_string()))?;
        if bytes.len() > T::MAX_LEN {
            return Err(SignError(format!(
                "{} bytes are more than the {} that {} allows",
                bytes.len(),
                T::MAX_LEN,
                T::DOMAIN
            )));
        }
        let sig = signer.sign(T::DOMAIN, &bytes)?;
        Ok(Self {
            bytes,
            key: signer.public(),
            sig,
            _payload: PhantomData,
        })
    }

    pub fn verify(&self, key: &PublicKey) -> Result<Verified<T>, VerifyError> {
        self.check(key)?;
        self.decode()
            .map(Verified)
            .map_err(|_| VerifyError::Undecodable)
    }

    /// Checks the signature without reading the payload.
    pub fn check(&self, key: &PublicKey) -> Result<(), VerifyError> {
        if self.bytes.len() > T::MAX_LEN {
            return Err(VerifyError::TooLarge);
        }
        if self.key != *key {
            return Err(VerifyError::WrongKey);
        }
        if !key.verify(T::DOMAIN, &self.bytes, &self.sig) {
            return Err(VerifyError::BadSignature);
        }
        Ok(())
    }

    /// Reads the payload to find out which key to verify with. Nothing may act on the result.
    pub fn peek_unverified(&self) -> Result<T, VerifyError> {
        if self.bytes.len() > T::MAX_LEN {
            return Err(VerifyError::TooLarge);
        }
        self.decode()
    }

    /// Names the payload in chains and logs. Two signatures over one payload have one digest.
    pub fn digest(&self) -> Blake3 {
        Blake3::of(&[T::DOMAIN.as_bytes(), &[0], &self.bytes].concat())
    }

    pub fn from_token(token: &str) -> Result<Self, VerifyError> {
        if token.len() > Self::MAX_TOKEN_LEN {
            return Err(VerifyError::TooLarge);
        }
        let raw = BASE64URL_NOPAD
            .decode(token.as_bytes())
            .map_err(|_| VerifyError::Malformed)?;
        Self::from_parts(exactly(&raw)?)
    }

    fn from_parts((bytes, key, sig): (Vec<u8>, PublicKey, Signature)) -> Result<Self, VerifyError> {
        if bytes.len() > T::MAX_LEN {
            return Err(VerifyError::TooLarge);
        }
        Ok(Self {
            bytes,
            key,
            sig,
            _payload: PhantomData,
        })
    }

    fn decode(&self) -> Result<T, VerifyError> {
        exactly(&self.bytes)
    }
}

/// Decodes a value that must fill all of `bytes`.
fn exactly<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, VerifyError> {
    match postcard::take_from_bytes(bytes) {
        Ok((value, [])) => Ok(value),
        _ => Err(VerifyError::Malformed),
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

impl<T: SignedPayload> FromStr for Signed<T> {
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

impl<'de, T: SignedPayload> Deserialize<'de> for Signed<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let token = String::deserialize(deserializer)?;
            Self::from_token(&token).map_err(serde::de::Error::custom)
        } else {
            let parts = Deserialize::deserialize(deserializer)?;
            Self::from_parts(parts).map_err(serde::de::Error::custom)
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::key;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Note {
        text: String,
        next: Option<u32>,
    }

    impl SignedPayload for Note {
        const DOMAIN: &'static str = "berth/test/v1";
        const MAX_LEN: usize = 64;
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct OtherNote(Note);

    impl SignedPayload for OtherNote {
        const DOMAIN: &'static str = "berth/other/v1";
        const MAX_LEN: usize = 64;
    }

    fn note(text: &str) -> Note {
        Note {
            text: text.into(),
            next: None,
        }
    }

    #[test]
    fn tokens_and_json_carry_the_same_signed_note() {
        let signed = Signed::sign(&note("hello"), &key(1)).unwrap();
        let parsed: Signed<Note> = signed.to_token().parse().unwrap();
        assert_eq!(parsed, signed);
        assert_eq!(*parsed.verify(&key(1).public()).unwrap(), note("hello"));

        let json = serde_json::to_string(&signed).unwrap();
        assert_eq!(json, format!("\"{signed}\""));
        assert_eq!(serde_json::from_str::<Signed<Note>>(&json).unwrap(), signed);

        let binary = postcard::to_stdvec(&signed).unwrap();
        assert_eq!(
            postcard::from_bytes::<Signed<Note>>(&binary).unwrap(),
            signed
        );
    }

    #[test]
    fn only_the_expected_key_verifies() {
        let signed = Signed::sign(&note("hello"), &key(1)).unwrap();
        assert_eq!(
            signed.verify(&key(2).public()).unwrap_err(),
            VerifyError::WrongKey
        );
        let forged = Signed::<Note> {
            key: key(2).public(),
            ..signed
        };
        assert_eq!(
            forged.verify(&key(2).public()).unwrap_err(),
            VerifyError::BadSignature
        );
    }

    #[test]
    fn a_signature_for_one_purpose_does_not_serve_another() {
        let signed = Signed::sign(&note("hello"), &key(1)).unwrap();
        let moved = Signed::<OtherNote>::from_token(&signed.to_token()).unwrap();
        assert_eq!(
            moved.verify(&key(1).public()).unwrap_err(),
            VerifyError::BadSignature
        );
        assert_ne!(moved.digest(), signed.digest());
    }

    #[test]
    fn long_payloads_are_refused_on_both_sides() {
        assert!(Signed::sign(&note(&"x".repeat(80)), &key(1)).is_err());
        let long = BASE64URL_NOPAD.encode(&[0; 400]);
        assert_eq!(
            Signed::<Note>::from_token(&long).unwrap_err(),
            VerifyError::TooLarge
        );
    }

    #[test]
    fn a_payload_with_trailing_bytes_is_not_read() {
        let signer = key(1);
        let mut bytes = postcard::to_stdvec(&note("hello")).unwrap();
        bytes.push(0);
        let sig = signer.sign(Note::DOMAIN, &bytes).unwrap();
        let signed = Signed::<Note>::from_parts((bytes, signer.public(), sig)).unwrap();
        assert_eq!(
            signed.verify(&signer.public()).unwrap_err(),
            VerifyError::Undecodable
        );
    }

    proptest! {
        #[test]
        fn any_changed_bit_is_noticed(text in "[a-z]{0,20}", next: Option<u32>, bit: prop::sample::Index) {
            let signed = Signed::sign(&Note { text, next }, &key(1)).unwrap();
            let mut raw = BASE64URL_NOPAD.decode(signed.to_token().as_bytes()).unwrap();
            let bit = bit.index(raw.len() * 8);
            raw[bit / 8] ^= 1 << (bit % 8);
            let verified = Signed::<Note>::from_token(&BASE64URL_NOPAD.encode(&raw))
                .and_then(|tampered| tampered.verify(&key(1).public()));
            prop_assert!(verified.is_err());
        }

        #[test]
        fn arbitrary_text_never_panics(text in ".{0,200}") {
            let _ = Signed::<Note>::from_token(&text);
        }

        #[test]
        fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
            if let Ok(signed) = Signed::<Note>::from_token(&BASE64URL_NOPAD.encode(&bytes)) {
                prop_assert!(signed.verify(&key(1).public()).is_err());
            }
        }
    }
}
