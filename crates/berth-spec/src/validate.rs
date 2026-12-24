use std::fmt;

use berth_types::Blake3;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::VmSpec;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FieldError {
    /// Dotted path from the spec's root, such as `disks.root.size`.
    pub path: String,
    pub code: String,
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// Checks what the types cannot express, and reports every problem at once.
pub fn validate(_spec: &VmSpec) -> Result<(), Vec<FieldError>> {
    todo!()
}

/// Digest of the spec as canonical JSON: sorted keys, no nulls, no floats.
pub fn spec_hash(_spec: &VmSpec) -> Blake3 {
    todo!()
}
