//! Changes of a VM that exists.

use berth_api::{Problem, ProblemCode};
use berth_service::WriteOptions;
use berth_spec::VmSpec;
use berth_store::{StoreError, Version};
use serde_json::Value;

use crate::records::VmRow;

/// A version that was never given out cannot be the current one.
pub fn version(resource_version: &str) -> Result<Version, Problem> {
    let version = resource_version.parse().map(Version);
    version.map_err(|_| Problem::from(StoreError::Stale))
}

/// Whether the caller may change a VM that somebody else looks after.
pub fn check_manager(row: &VmRow, options: &WriteOptions) -> Result<(), Problem> {
    match (&row.manager, &options.manager) {
        (Some(manager), caller) if caller.as_ref() != Some(manager) && !options.force => {
            let detail = format!("{manager} manages this VM");
            Err(Problem::new(ProblemCode::ManagedByOther, detail))
        }
        (None, Some(manager)) if !options.adopt => {
            let detail = format!("the VM exists, and {manager} did not make it");
            Err(Problem::new(ProblemCode::ExistsUnmanaged, detail))
        }
        _ => Ok(()),
    }
}

/// The parts of a spec that a running VM was started with. Everything else applies at once.
const HARDWARE: &[&str] = &[
    "arch",
    "cloudInit",
    "cpu",
    "disks",
    "firmware",
    "memory",
    "nics",
    "stop",
];

/// The fields of the hardware that differ, as paths.
pub fn hardware_changes(from: &VmSpec, to: &VmSpec) -> Vec<String> {
    let json = |spec| serde_json::to_value(spec).unwrap_or_default();
    let (from, to) = (json(from), json(to));
    let mut paths = Vec::new();
    for field in HARDWARE {
        differences(&from[*field], &to[*field], (*field).to_owned(), &mut paths);
    }
    paths
}

fn differences(from: &Value, to: &Value, path: String, paths: &mut Vec<String>) {
    match (from, to) {
        (Value::Object(from), Value::Object(to)) => {
            let added = to.keys().filter(|key| !from.contains_key(*key));
            for key in from.keys().chain(added) {
                let field = |object: &serde_json::Map<_, _>| object.get(key).cloned();
                let (from, to) = (field(from), field(to));
                let path = format!("{path}.{key}");
                differences(
                    &from.unwrap_or_default(),
                    &to.unwrap_or_default(),
                    path,
                    paths,
                );
            }
        }
        _ if from != to => paths.push(path),
        _ => {}
    }
}
