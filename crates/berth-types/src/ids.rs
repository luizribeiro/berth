use std::{fmt, str::FromStr};

use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use uuid::{Builder, Uuid, Version};

use crate::{Blake3, Millis, Name, ParseError, UnixMillis};

macro_rules! key_id {
    ($name:ident, $schema:literal, $prefix:literal, $pattern:literal) => {
        /// The first 16 bytes of a BLAKE3 digest, written as a prefix and lowercase base32.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; 16]);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            pub const fn new(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }

            pub fn from_digest(digest: &Blake3) -> Self {
                let mut id = [0; 16];
                id.copy_from_slice(&digest.as_bytes()[..16]);
                Self(id)
            }

            pub const fn as_bytes(&self) -> &[u8; 16] {
                &self.0
            }

            fn from_slice(bytes: &[u8]) -> Result<Self, ParseError> {
                bytes
                    .try_into()
                    .map(Self)
                    .map_err(|_| ParseError::new(stringify!($name), "must be 16 bytes"))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str($prefix)?;
                f.write_str(&BASE32_NOPAD.encode(&self.0).to_ascii_lowercase())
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
                const KIND: &str = stringify!($name);
                let body = text
                    .strip_prefix($prefix)
                    .ok_or(ParseError::new(KIND, concat!("must start with ", $prefix)))?;
                if body.bytes().any(|b| b.is_ascii_uppercase()) {
                    return Err(ParseError::new(KIND, "must be lowercase"));
                }
                let bytes = BASE32_NOPAD
                    .decode(body.to_ascii_uppercase().as_bytes())
                    .map_err(|_| ParseError::new(KIND, "must be unpadded base32"))?;
                Self::from_slice(&bytes)
            }
        }

        crate::bytes_serde!($name, $schema, $pattern, $name::from_slice);
    };
}

key_id!(NodeId, "NodeId", "n_", "^n_[a-z2-7]{26}$");
key_id!(DeviceId, "DeviceId", "d_", "^d_[a-z2-7]{26}$");
key_id!(TokenId, "TokenId", "t_", "^t_[a-z2-7]{26}$");
key_id!(FleetId, "FleetId", "f_", "^f_[a-z2-7]{26}$");
key_id!(InviteId, "InviteId", "i_", "^i_[a-z2-7]{26}$");
key_id!(ObjectId, "ObjectId", "o_", "^o_[a-z2-7]{26}$");

impl ObjectId {
    /// Of what comes with berth and nobody can delete, such as the built-in roles.
    pub const BUILTIN: Self = Self::new([0; 16]);
    /// Of an object while somebody tries out what the change that makes it would do.
    pub const DRAFT: Self = Self::new([0xff; 16]);
}

/// A name, and which one it means of all the objects that ever have it.
///
/// Names are free again once their object is deleted. Whatever is signed or stored where that can
/// be missed names an object like this, so that the next one of the same name gets nothing from it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UniqueName {
    pub name: Name,
    /// From the digest of the change that made the object.
    pub id: ObjectId,
}

impl fmt::Display for UniqueName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)
    }
}

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            /// Builds a UUIDv7, so identifiers sort by creation time.
            pub fn new(now: UnixMillis, rand: [u8; 10]) -> Self {
                Self(Builder::from_unix_timestamp_millis(now.0, &rand).into_uuid())
            }

            /// The time in the identifier, which whoever made it chose.
            pub fn time(&self) -> UnixMillis {
                let bytes = self.0.as_bytes();
                UnixMillis(bytes[..6].iter().fold(0, |time, &b| (time << 8) | u64::from(b)))
            }

            /// Whether the identifier claims to be made within `window` of `now`.
            pub fn is_fresh(&self, now: UnixMillis, window: Millis) -> bool {
                self.time().0.abs_diff(now.0) <= window.0
            }

            pub const fn as_uuid(&self) -> &Uuid {
                &self.0
            }

            fn checked(uuid: Uuid) -> Result<Self, ParseError> {
                if uuid.get_version() == Some(Version::SortRand) {
                    Ok(Self(uuid))
                } else {
                    Err(ParseError::new(stringify!($name), "must be a version 7 UUID"))
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.hyphenated().fmt(f)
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
                let uuid = Uuid::try_parse(text)
                    .map_err(|_| ParseError::new(stringify!($name), "must be a UUID"))?;
                Self::checked(uuid)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.0.serialize(s)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Self::checked(Uuid::deserialize(d)?).map_err(D::Error::custom)
            }
        }

        #[cfg(feature = "schema")]
        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({ "type": "string", "format": "uuid" })
            }
        }
    };
}

uuid_id!(VmId);
uuid_id!(VolumeId);
uuid_id!(OperationId);
uuid_id!(ReservationId);
uuid_id!(LeaseId);
uuid_id!(BackupId);
uuid_id!(
    /// Backups that share a key and their unchanged pieces.
    SeriesId
);
uuid_id!(
    /// Changes on every VMM start, so nothing issued to one run of a VM is valid in the next.
    Incarnation
);

macro_rules! id_or_name {
    ($name:ident, $id:ty, $schema:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            Id($id),
            Name(Name),
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    Self::Id(id) => id.fmt(f),
                    Self::Name(name) => name.fmt(f),
                }
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(text: &str) -> Result<Self, ParseError> {
                match text.parse() {
                    Ok(id) => Ok(Self::Id(id)),
                    Err(_) => text.parse().map(Self::Name),
                }
            }
        }

        crate::text_serde!($name, $schema, "^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$");
    };
}

id_or_name!(VmRef, VmId, "VmRef");
id_or_name!(VolumeRef, VolumeId, "VolumeRef");
