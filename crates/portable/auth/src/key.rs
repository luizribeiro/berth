use std::{fmt, str::FromStr};

use berth_types::{Blake3, ParseError};
use data_encoding::BASE64URL_NOPAD;
use p256::{
    ecdsa::{
        Signature as P256Signature, SigningKey, VerifyingKey,
        signature::{MultipartSigner as _, MultipartVerifier as _},
    },
    elliptic_curve::Generate as _,
    pkcs8::{DecodePrivateKey as _, EncodePrivateKey as _, LineEnding},
};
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
    pub fn verify(&self, domain: &str, bytes: &[u8], signature: &Signature) -> bool {
        let Ok(key) = VerifyingKey::from_sec1_bytes(&self.0) else {
            return false;
        };
        P256Signature::from_slice(&signature.0).is_ok_and(|signature| {
            signature.normalize_s() == signature
                && key
                    .multipart_verify(&[domain.as_bytes(), &[0], bytes], &signature)
                    .is_ok()
        })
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
    const INVALID: ParseError = ParseError::new("SoftwareKey", "must be a P-256 private key");

    pub fn generate(rng: &mut impl CryptoRng) -> Self {
        Self(SigningKey::generate_from_rng(rng))
    }

    pub fn from_pem(pkcs8: &str) -> Result<Self, ParseError> {
        SigningKey::from_pkcs8_pem(pkcs8)
            .map(Self)
            .map_err(|_| Self::INVALID)
    }

    pub fn to_pem(&self) -> Result<Zeroizing<String>, SignError> {
        self.0
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|error| SignError(error.to_string()))
    }

    /// The 32 byte scalar, for the one-time key inside an invite.
    pub fn from_secret(bytes: &[u8]) -> Result<Self, ParseError> {
        SigningKey::from_slice(bytes)
            .map(Self)
            .map_err(|_| Self::INVALID)
    }

    pub fn to_secret(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.0.to_bytes().into())
    }
}

impl Signer for SoftwareKey {
    fn public(&self) -> PublicKey {
        let point = self.0.verifying_key().to_sec1_point(true);
        let mut bytes = [0; 33];
        bytes.copy_from_slice(point.as_bytes());
        PublicKey(bytes)
    }

    fn sign(&self, domain: &str, bytes: &[u8]) -> Result<Signature, SignError> {
        let signature: P256Signature = self
            .0
            .try_multipart_sign(&[domain.as_bytes(), &[0], bytes])
            .map_err(|error| SignError(error.to_string()))?;
        Ok(Signature(signature.normalize_s().to_bytes().into()))
    }
}

impl fmt::Debug for SoftwareKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SoftwareKey(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::key;

    const DOMAIN: &str = "berth/test/v1";

    #[test]
    fn a_signature_holds_for_its_message_domain_and_key_only() {
        let signer = key(1);
        let signature = signer.sign(DOMAIN, b"message").unwrap();
        assert!(signer.public().verify(DOMAIN, b"message", &signature));
        assert!(!signer.public().verify(DOMAIN, b"massage", &signature));
        assert!(
            !signer
                .public()
                .verify("berth/test/v2", b"message", &signature)
        );
        assert!(!key(2).public().verify(DOMAIN, b"message", &signature));
    }

    #[test]
    fn bytes_cannot_move_between_domain_and_message() {
        let signer = key(1);
        let signature = signer.sign("a", b"bc").unwrap();
        assert!(!signer.public().verify("ab", b"c", &signature));
    }

    /// Otherwise anyone could turn one signature into a second one and defeat deduplication.
    #[test]
    fn the_high_s_twin_of_a_signature_is_refused() {
        let signer = key(1);
        let signature = signer.sign(DOMAIN, b"message").unwrap();
        let low = P256Signature::from_slice(&signature.0).unwrap();
        let high = P256Signature::from_scalars(low.r(), -low.s()).unwrap();
        assert_eq!(high.normalize_s(), low);
        let twin = Signature::from_slice(&high.to_bytes()).unwrap();
        assert!(!signer.public().verify(DOMAIN, b"message", &twin));
    }

    #[test]
    fn private_keys_survive_both_encodings() {
        let original = key(1);
        let pem = original.to_pem().unwrap();
        assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----"));
        let from_pem = SoftwareKey::from_pem(&pem).unwrap();
        let from_secret = SoftwareKey::from_secret(&*original.to_secret()).unwrap();
        assert_eq!(from_pem.public(), original.public());
        assert_eq!(from_secret.public(), original.public());
        assert!(SoftwareKey::from_pem("not a key").is_err());
        assert!(SoftwareKey::from_secret(&[0; 32]).is_err());
    }

    #[test]
    fn generated_keys_differ() {
        let mut rng = rand::rng();
        let first = SoftwareKey::generate(&mut rng);
        assert_ne!(first.public(), SoftwareKey::generate(&mut rng).public());
    }

    #[test]
    fn public_keys_must_be_compressed_points() {
        let text = key(1).public().to_string();
        assert_eq!(text.parse::<PublicKey>().unwrap(), key(1).public());
        assert!(PublicKey::from_slice(&[2; 32]).is_err());
        assert!(PublicKey::from_slice(&[0xff; 33]).is_err());
    }

    #[test]
    fn debug_output_hides_the_private_key() {
        assert_eq!(format!("{:?}", key(1)), "SoftwareKey(..)");
    }
}
