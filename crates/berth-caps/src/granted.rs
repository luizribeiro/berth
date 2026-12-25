use std::{collections::BTreeSet, fmt, str::FromStr};

use berth_types::ParseError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use crate::{Cap, CapSet};

/// The key of a capability, also of one that only a newer release knows. Whoever stores a VM or shows
/// one uses these, so that one VM with something new does not make all of them unreadable.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapKey {
    Known(Cap),
    Unknown(String),
}

impl CapKey {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(cap) => cap.key(),
            Self::Unknown(key) => key,
        }
    }
}

impl From<Cap> for CapKey {
    fn from(cap: Cap) -> Self {
        Self::Known(cap)
    }
}

impl fmt::Display for CapKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

impl FromStr for CapKey {
    type Err = ParseError;

    fn from_str(key: &str) -> Result<Self, ParseError> {
        if let Ok(cap) = key.parse() {
            return Ok(Self::Known(cap));
        }
        let is_plain = |byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-');
        if (1..=64).contains(&key.len()) && key.bytes().all(is_plain) {
            return Ok(Self::Unknown(key.to_owned()));
        }
        let reason = "expected 1 to 64 of a-z, 0-9, `.` and `-`";
        Err(ParseError::new("capability", reason))
    }
}

impl Serialize for CapKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CapKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key = String::deserialize(deserializer)?;
        key.parse().map_err(D::Error::custom)
    }
}

/// What a VM has of its backend, as the record of the VM says it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "BTreeSet<CapKey>", into = "BTreeSet<CapKey>")]
pub struct Granted {
    pub caps: CapSet,
    /// Given by a newer release that ran here before. The VM still has it, and no backend of this
    /// release can say that it goes on giving it.
    pub unknown: BTreeSet<String>,
}

impl From<BTreeSet<CapKey>> for Granted {
    fn from(keys: BTreeSet<CapKey>) -> Self {
        let mut granted = Self::default();
        for key in keys {
            match key {
                CapKey::Known(cap) => drop(granted.caps.insert(cap)),
                CapKey::Unknown(key) => drop(granted.unknown.insert(key)),
            }
        }
        granted
    }
}

impl From<Granted> for BTreeSet<CapKey> {
    fn from(granted: Granted) -> Self {
        let unknown = granted.unknown.into_iter().map(CapKey::Unknown);
        let known = granted.caps.into_iter().map(CapKey::Known);
        known.chain(unknown).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_newer_release_granted_stays_written_down() {
        let json = r#"["stop.acpi","cpu.nested"]"#;
        let granted: Granted = serde_json::from_str(json).unwrap();
        assert_eq!(granted.caps, [Cap::AcpiShutdown].into());
        assert_eq!(granted.unknown, ["cpu.nested".to_owned()].into());
        assert_eq!(serde_json::to_string(&granted).unwrap(), json);
    }

    #[test]
    fn a_key_cannot_hold_what_would_change_a_message() {
        for wrong in ["", "Cpu", "a b", "a\u{1b}[1m", &"a".repeat(65)] {
            assert!(wrong.parse::<CapKey>().is_err(), "{wrong:?}");
        }
    }
}
