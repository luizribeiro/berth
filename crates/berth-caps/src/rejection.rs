use std::fmt;

use berth_types::Arch;
use serde::{Deserialize, Serialize};

use crate::{Cap, CapSet};

/// One reason a backend cannot run a spec, tied to the field that asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    /// Empty when no change to the VM would help.
    pub path: String,
    pub needs: Need,
    pub hint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Need {
    Cap(Cap),
    /// The backend has each of these, but not together in one VM.
    Combination(CapSet),
    Arch(Arch),
    Limit {
        name: String,
        max: u64,
    },
    /// The guest can have this CPU model on another host.
    CpuModel(String),
    /// What the operator must change on the host.
    HostConfig(String),
    /// The resolved spec contradicts itself, which is a mistake in berth.
    ConsistentSpec,
}

/// Always the full list, never only the first problem.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Rejections(pub Vec<Rejection>);

impl Rejections {
    pub fn push(&mut self, path: impl Into<String>, needs: Need, hint: impl Into<String>) {
        self.0.push(Rejection {
            path: path.into(),
            needs,
            hint: hint.into(),
        });
    }

    pub fn into_result(self) -> Result<(), Self> {
        if self.0.is_empty() { Ok(()) } else { Err(self) }
    }
}

impl fmt::Display for Rejections {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, rejection) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            if !rejection.path.is_empty() {
                write!(f, "{}: ", rejection.path)?;
            }
            f.write_str(&rejection.hint)?;
        }
        Ok(())
    }
}

impl std::error::Error for Rejections {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_problem_is_reported() {
        let mut rejections = Rejections::default();
        assert_eq!(rejections.clone().into_result(), Ok(()));
        rejections.push("arch", Need::Arch(Arch::X86_64), "runs x86_64 only");
        rejections.push(
            "nics.lan",
            Need::Cap(Cap::StableMac),
            "cannot set a MAC address",
        );
        assert_eq!(
            rejections.into_result().unwrap_err().to_string(),
            "arch: runs x86_64 only; nics.lan: cannot set a MAC address"
        );
    }
}
