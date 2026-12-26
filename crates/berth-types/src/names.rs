use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{ParseError, VmId};

pub const DEFAULT_PROJECT: &str = "default";

macro_rules! bounded_string {
    ($(#[$doc:meta])* $name:ident, $schema:literal, $pattern:literal, $valid:expr, $reason:literal) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ParseError;

            fn try_from(text: String) -> Result<Self, ParseError> {
                let valid: fn(&str) -> bool = $valid;
                if valid(&text) {
                    Ok(Self(text))
                } else {
                    Err(ParseError::new($schema, $reason))
                }
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(text: &str) -> Result<Self, ParseError> {
                Self::try_from(text.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(&self.0, f)
            }
        }

        crate::text_serde!($name, $schema, $pattern);
    };
}

fn is_lower_alnum(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn is_dns_label(text: &str, max: usize) -> bool {
    let bytes = text.as_bytes();
    (1..=max).contains(&bytes.len())
        && bytes.iter().all(|&b| is_lower_alnum(b) || b == b'-')
        && is_lower_alnum(bytes[0])
        && is_lower_alnum(bytes[bytes.len() - 1])
}

fn is_login_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !b".-".contains(&bytes[0])
}

fn is_label_key(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
}

fn is_label_value(text: &str) -> bool {
    text.len() <= 63
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

bounded_string!(
    /// An RFC 1123 label that nobody can mistake for an ID, because most commands take either.
    Name,
    "Name",
    "^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$",
    |text| is_dns_label(text, 63) && text.parse::<VmId>().is_err(),
    "must be 1 to 63 characters from a-z, 0-9 and '-', without a leading or trailing '-', and \
     must not look like an ID"
);
bounded_string!(
    /// Short enough that socket paths built from it stay under the 108 byte limit.
    InstanceName,
    "InstanceName",
    "^[a-z0-9]([a-z0-9-]{0,22}[a-z0-9])?$",
    |text| is_dns_label(text, 24),
    "must be 1 to 24 characters from a-z, 0-9 and '-', without a leading or trailing '-'"
);
bounded_string!(
    /// An account in a guest. It becomes an argument of ssh and the name of a file, so it cannot
    /// begin with what would make it an option or a hidden file.
    LoginName,
    "LoginName",
    "^[A-Za-z0-9_][A-Za-z0-9_.-]{0,31}$",
    is_login_name,
    "must be 1 to 32 characters from A-Z, a-z, 0-9 and '_.-', without a leading '.' or '-'"
);
bounded_string!(
    NetworkName,
    "NetworkName",
    "^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$",
    |text| is_dns_label(text, 63),
    "must be 1 to 63 characters from a-z, 0-9 and '-', without a leading or trailing '-'"
);
bounded_string!(
    LabelKey,
    "LabelKey",
    "^[A-Za-z0-9]([A-Za-z0-9._/-]{0,61}[A-Za-z0-9])?$",
    is_label_key,
    "must be 1 to 63 characters from A-Z, a-z, 0-9 and '-_./', starting and ending alphanumeric"
);
bounded_string!(
    LabelValue,
    "LabelValue",
    "^[A-Za-z0-9._-]{0,63}$",
    is_label_value,
    "must be at most 63 characters from A-Z, a-z, 0-9 and '-_.'"
);

impl Name {
    pub fn default_project() -> Self {
        Self(DEFAULT_PROJECT.to_owned())
    }

    /// The only object with settings for a whole fleet.
    pub fn fleet_settings() -> Self {
        Self("fleet".to_owned())
    }

    /// The storage pool that every node has.
    pub fn default_storage() -> Self {
        Self("default".to_owned())
    }

    /// The disk that holds the operating system of a VM.
    pub fn root_disk() -> Self {
        Self("root".to_owned())
    }

    /// The network interface of a VM that names none.
    pub fn default_nic() -> Self {
        Self("lan".to_owned())
    }
}

impl NetworkName {
    /// The only network berth offers so far: user-mode networking through passt.
    pub fn user() -> Self {
        Self("user".to_owned())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct Labels(pub BTreeMap<LabelKey, LabelValue>);

impl Labels {
    pub fn contains_all(&self, required: &Self) -> bool {
        required
            .0
            .iter()
            .all(|(key, value)| self.0.get(key) == Some(value))
    }
}
