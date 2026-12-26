use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! unit {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl $name {
            #[must_use]
            pub const fn saturating_add(self, other: Self) -> Self {
                Self(self.0.saturating_add(other.0))
            }

            #[must_use]
            pub const fn saturating_sub(self, other: Self) -> Self {
                Self(self.0.saturating_sub(other.0))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

unit!(
    /// A duration, or a point on the caller's monotonic clock.
    Millis
);
unit!(
    /// Wall-clock milliseconds since the Unix epoch.
    UnixMillis
);
unit!(Generation);
unit!(Epoch);
unit!(MiB);
unit!(GiB);

impl UnixMillis {
    #[must_use]
    pub const fn after(self, delay: Millis) -> Self {
        Self(self.0.saturating_add(delay.0))
    }
}

/// A time as people write it for berth, such as `90m` or `7d`.
pub fn time_text(seconds: u64) -> String {
    let units = [(24 * 60 * 60, "d"), (60 * 60, "h"), (60, "m")];
    let is_whole = |unit: u64| seconds >= unit && seconds.is_multiple_of(unit);
    let unit = units.into_iter().find(|(unit, _)| is_whole(*unit));
    let (unit, letter) = unit.unwrap_or((1, "s"));
    format!("{}{letter}", seconds / unit)
}

impl MiB {
    pub const fn checked_bytes(self) -> Option<u64> {
        self.0.checked_mul(1 << 20)
    }
}

impl GiB {
    pub const fn checked_bytes(self) -> Option<u64> {
        self.0.checked_mul(1 << 30)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_has_the_largest_unit_that_fits() {
        for (seconds, text) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (90, "90s"),
            (5400, "90m"),
            (3600, "1h"),
            (90_000, "25h"),
            (604_800, "7d"),
        ] {
            assert_eq!(time_text(seconds), text);
        }
    }
}
