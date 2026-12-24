use std::fmt;

use berth_types::Arch;
use serde::{Deserialize, Serialize};

use crate::{Cap, CapSet};

/// One reason a backend cannot run a spec, tied to the field that asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejection {
    pub path: String,
    pub needs: Need,
    pub hint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Need {
    Cap(Cap),
    Combination(CapSet),
    Arch(Arch),
    Limit { name: String, max: u64 },
    HostConfig(String),
}

/// Always the full list, never only the first problem.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Rejections(pub Vec<Rejection>);

impl fmt::Display for Rejections {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, rejection) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{}: {}", rejection.path, rejection.hint)?;
        }
        Ok(())
    }
}

impl std::error::Error for Rejections {}
