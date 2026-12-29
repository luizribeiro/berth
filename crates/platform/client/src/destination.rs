use std::{fmt, str::FromStr};

use roost_types::{Name, ParseError};

// No name has an `@`, so these never stand for a fleet.
const LOCAL: &str = "@local";
const SYSTEM: &str = "@system";

/// What a context names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    /// A saved fleet.
    Fleet(Name),
    /// The user's instance `default` on this machine.
    Local,
    /// The system service of this machine.
    System,
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fleet(name) => name.fmt(f),
            Self::Local => f.pad(LOCAL),
            Self::System => f.pad(SYSTEM),
        }
    }
}

impl FromStr for Destination {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        match text {
            LOCAL => Ok(Self::Local),
            SYSTEM => Ok(Self::System),
            name => name.parse().map(Self::Fleet),
        }
    }
}

impl TryFrom<String> for Destination {
    type Error = ParseError;

    fn try_from(text: String) -> Result<Self, ParseError> {
        text.parse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_is_not_written_like_a_fleet() {
        let fleet = |name: &str| Destination::Fleet(name.parse().unwrap());
        for (text, destination) in [
            ("home", fleet("home")),
            ("local", fleet("local")),
            ("system", fleet("system")),
            ("@local", Destination::Local),
            ("@system", Destination::System),
        ] {
            assert_eq!(text.parse(), Ok(destination.clone()));
            assert_eq!(destination.to_string(), text);
        }
        for bad in ["", "@", "@home", "Home"] {
            assert!(bad.parse::<Destination>().is_err(), "{bad:?}");
        }
    }
}
