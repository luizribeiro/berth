//! Real daemons in temporary directories. Tests that need guests are ignored by default;
//! `just e2e <file>` builds what they need and runs them.

mod client_env;
mod env;
mod fleet;
mod guests;
mod instance;

pub use client_env::{ClientEnv, run};
pub use env::{bin, bundle, fixture};
pub use fleet::Member;
pub use guests::BOOT_ID;
pub use instance::{Instance, InstanceOptions};

pub fn assert_vm_identity(original: &berth_api::Vm, current: &berth_api::Vm) {
    assert_eq!(current.metadata.id, original.metadata.id);
    assert_eq!(current.metadata.project_id, original.metadata.project_id);
    assert_eq!(current.metadata.owner, original.metadata.owner);
    assert_eq!(current.status.disks, original.status.disks);
    assert_eq!(current.status.nics.len(), original.status.nics.len());
    for (here, there) in current.status.nics.iter().zip(&original.status.nics) {
        assert_eq!((&here.name, here.mac), (&there.name, there.mac));
    }
}

/// The CLI asks for the final eight characters to confirm receipt of the sheet.
pub fn confirmation(sheet: &str) -> &str {
    let mut keys = sheet
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("AGE-SECRET-KEY-PQ-1"));
    let key = keys.next().expect("missing recovery key");
    assert!(keys.next().is_none() && key.is_ascii() && !key.contains(char::is_whitespace));
    &key[key.len() - 8..]
}
