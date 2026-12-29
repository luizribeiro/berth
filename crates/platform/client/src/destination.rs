use std::{fmt, str::FromStr};

use roost_types::{Name, ParseError};

const LOCAL: &str = "local";
const SYSTEM: &str = "system";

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

impl Destination {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Fleet(name) => name.as_str(),
            Self::Local => LOCAL,
            Self::System => SYSTEM,
        }
    }

    pub fn check_fleet_name(name: &str) -> Result<(), String> {
        if matches!(name, LOCAL | SYSTEM) {
            return Err(format!(
                "{name} is this machine, so no fleet can have that name"
            ));
        }
        Ok(())
    }
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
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
    fn a_destination_is_written_as_it_is_read() {
        let fleet = |name: &str| Destination::Fleet(name.parse().unwrap());
        for (text, destination) in [
            ("home", fleet("home")),
            ("local", Destination::Local),
            ("system", Destination::System),
        ] {
            assert_eq!(text.parse(), Ok(destination.clone()));
            assert_eq!(destination.to_string(), text);
        }
        for bad in ["", "@", "@home", "@local", "@system", "Home"] {
            assert!(bad.parse::<Destination>().is_err(), "{bad:?}");
        }
    }
}
