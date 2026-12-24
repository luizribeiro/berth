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
