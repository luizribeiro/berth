//! What a VM should be: the user's spec, its resolved form, and the identity the guest sees.
#![allow(clippy::todo)]

mod abi;
mod placement;
mod resolved;
mod validate;
mod vm;

pub use abi::{FirmwareAbi, GuestAbi, PciDevice};
pub use berth_auth::DelegateSpec;
pub use placement::{PlacementPrefer, PlacementRequire, PlacementSpec, PlacementTarget, Strategy};
pub use resolved::{
    GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic, ResolvedVmSpec, mint,
};
pub use validate::{FieldError, spec_hash, validate};
pub use vm::{
    CloudInitSpec, CpuModel, CpuSpec, DiskSource, DiskSpec, FirmwareKind, FirmwareSpec, ImageRef,
    MemorySpec, NicSpec, PortForward, RunStrategy, StopPolicy, VmClass, VmPhase, VmSpec,
};
