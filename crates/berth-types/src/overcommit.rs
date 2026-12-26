use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::ParseError;

/// How many times a host gives out what it has. A number with at most two decimals, such as 4 or 1.5,
/// and never less than 1: whoever offers less than there is says how much.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Overcommit {
    hundredths: u16,
}

impl Overcommit {
    /// Nothing is given out twice.
    pub const NONE: Self = Self { hundredths: 100 };
    /// For CPUs, unless somebody says otherwise. Most VMs wait most of the time.
    pub const CPU: Self = Self { hundredths: 400 };
    pub const MAX_CPU: Self = Self { hundredths: 1600 };
    pub const MAX_MEMORY: Self = Self { hundredths: 200 };

    /// What VMs together may have of an amount that the host has once.
    pub const fn of(self, amount: u64) -> u64 {
        amount.saturating_mul(self.hundredths as u64) / 100
    }

    fn new(factor: f64) -> Result<Self, ParseError> {
        let hundredths = (factor * 100.0).round();
        let is_exact = (factor * 100.0 - hundredths).abs() < 1e-6;
        if is_exact && (100.0..=f64::from(u16::MAX)).contains(&hundredths) {
            let hundredths = hundredths as u16;
            Ok(Self { hundredths })
        } else {
            let reason = "must be a number from 1 up with at most two decimals";
            Err(ParseError::new("Overcommit", reason))
        }
    }
}

impl fmt::Display for Overcommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (f64::from(self.hundredths) / 100.0).fmt(f)
    }
}

impl FromStr for Overcommit {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        Self::new(text.parse().unwrap_or(f64::NAN))
    }
}

impl Serialize for Overcommit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The same text as what people write, so 4 and not 4.0.
        if self.hundredths.is_multiple_of(100) {
            serializer.serialize_u16(self.hundredths / 100)
        } else {
            serializer.serialize_f64(f64::from(self.hundredths) / 100.0)
        }
    }
}

impl<'de> Deserialize<'de> for Overcommit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for Overcommit {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Overcommit".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "number", "minimum": 1 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_factor_is_the_number_that_somebody_wrote() {
        for (text, json, of_ten) in [
            ("1", "1", 10),
            ("4", "4", 40),
            ("1.5", "1.5", 15),
            ("1.25", "1.25", 12),
            ("1.1", "1.1", 11),
        ] {
            let factor: Overcommit = text.parse().unwrap();
            assert_eq!(factor.to_string(), text);
            assert_eq!(serde_json::to_string(&factor).unwrap(), json);
            assert_eq!(serde_json::from_str::<Overcommit>(json).unwrap(), factor);
            assert_eq!(factor.of(10), of_ten);
        }
        assert_eq!(
            serde_json::from_str::<Overcommit>("4.0").unwrap(),
            Overcommit::CPU
        );
        assert_eq!(Overcommit::MAX_CPU.of(u64::MAX), u64::MAX / 100);
    }

    #[test]
    fn a_factor_never_takes_anything_away() {
        for wrong in ["0", "0.99", "-4", "1.001", "700", "NaN", "inf", "four", ""] {
            wrong.parse::<Overcommit>().unwrap_err();
            assert!(
                serde_json::from_str::<Overcommit>(wrong).is_err(),
                "{wrong}"
            );
        }
    }
}
