use std::{fmt, str::FromStr};

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::ParseError;

macro_rules! digest {
    ($(#[$doc:meta])* $name:ident, $kind:literal, |$input:ident| $hash:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; 32]);

        impl $name {
            pub const fn new(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            pub fn of($input: &[u8]) -> Self {
                Self($hash)
            }

            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            fn from_slice(bytes: &[u8]) -> Result<Self, ParseError> {
                bytes
                    .try_into()
                    .map(Self)
                    .map_err(|_| ParseError::new($kind, "must be 32 bytes"))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&HEXLOWER.encode(&self.0))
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
                let bytes = HEXLOWER
                    .decode(text.as_bytes())
                    .map_err(|_| ParseError::new($kind, "must be lowercase hex"))?;
                Self::from_slice(&bytes)
            }
        }

        crate::bytes_serde!($name, $kind, "^[0-9a-f]{64}$", $name::from_slice);
    };
}

digest!(Sha256, "Sha256", |input| sha2::Sha256::digest(input).into());
digest!(Blake3, "Blake3", |input| *blake3::hash(input).as_bytes());

impl Blake3 {
    /// For content that somebody who sees the digest could guess: without the key nobody can check
    /// a guess.
    pub fn keyed(key: &[u8; 32], input: &[u8]) -> Self {
        Self(*blake3::keyed_hash(key, input).as_bytes())
    }
}

/// A fixed set of programs, named by the digest of the `bundle.toml` that lists them. A VM keeps the
/// runtime it was started with until its next generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct RuntimeId(pub Blake3);

impl RuntimeId {
    pub fn of(bundle: &[u8]) -> Self {
        Self(Blake3::of(bundle))
    }
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for RuntimeId {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        text.parse().map(Self)
    }
}

/// Opaque bytes, base64url in JSON.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bytes64(pub Vec<u8>);

impl Bytes64 {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    fn from_slice(bytes: &[u8]) -> Result<Self, ParseError> {
        Ok(Self(bytes.to_vec()))
    }
}

impl fmt::Display for Bytes64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE64URL_NOPAD.encode(&self.0))
    }
}

impl FromStr for Bytes64 {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        BASE64URL_NOPAD
            .decode(text.as_bytes())
            .map(Self)
            .map_err(|_| ParseError::new("Bytes64", "must be unpadded base64url"))
    }
}

crate::bytes_serde!(Bytes64, "Bytes64", "^[A-Za-z0-9_-]*$", Bytes64::from_slice);
