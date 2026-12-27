//! The one implementation of every change to the host. In user mode it runs inside berthd, and in
//! system mode inside berth-privd. Synchronous, so the privileged process needs no async runtime.

mod accounts;
mod archive;
mod backends;
mod bundle;
mod config;
mod console;
mod cpu;
#[cfg(target_os = "macos")]
pub mod darwin;
mod error;
mod executor;
mod facts;
mod files;
#[cfg(target_os = "macos")]
mod launchd;
#[cfg(target_os = "macos")]
pub use launchd::Launchd;
mod memory;
mod moving;
mod paths;
mod qcow2;
mod records;
mod render;
mod runtimes;
mod shutdown;
mod storage;
#[cfg(test)]
mod tests;
mod units;

pub use accounts::{daemon_uid, lock_vm, prepare_runtime, prepare_user, vm_uid};
pub use archive::{Archive, ArchiveDisk, check_not_held_down, hold_down, read_archive};
pub use backends::{Backend, BackendSelection};
pub use bundle::Bundle;
#[cfg(target_os = "macos")]
pub use bundle::{Hvf, Vz};
pub use config::storage_roots;
pub use console::Ring;
pub use error::HostError;
pub use executor::Executor;
pub use moving::lock_for_start;
pub use paths::{
    Env, INSTANCE_VAR, MODE_VAR, Paths, ProcessEnv, bundle_variable, instance_variable,
};
pub use records::{
    StartRecord, StopNote, exit_from_systemd, finish_run, read_exit, read_start, read_stop_request,
    take_stop_note, write_exit, write_start,
};
pub use render::{
    Programs, daemon_unit, install_units, relay_unit, remove_units, render_tmpfiles, render_units,
    vms_slice,
};
pub use runtimes::{current_launch, keep_programs, read_launch, runtime, stop_of_run};
pub use shutdown::limit_stops;
pub use storage::{ImageRecord, Purpose, VolumeRecord, find_image, find_volume};
pub use units::{MemoryUnits, RawUnit, Systemctl, UnitKind, UnitManager};
