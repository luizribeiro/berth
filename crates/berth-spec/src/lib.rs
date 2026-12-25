//! What a VM should be: the user's spec, its resolved form, and the identity the guest sees.

mod abi;
mod cpu;
mod merge;
mod needs;
mod placement;
mod resolve;
mod resolved;
mod validate;
mod vm;

pub use abi::{AbiPin, FirmwareAbi, GuestAbi, PciDevice};
pub use berth_auth::DelegateSpec;
pub use cpu::{CommonCpu, CpuModel, CpuModelName};
pub use merge::merge;
pub use placement::{PlacementPrefer, PlacementRequire, PlacementSpec, PlacementTarget, Strategy};
pub use resolve::{
    Asker, CompleteSpec, Completed, Level, SpecChange, built_in, drop_unusable, resolve, rewrite,
    validate_defaults,
};
pub use resolved::{
    GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic, ResolvedVmSpec, SEED_SERIAL, mint,
    mint_copy,
};
use validate::canonical_json;
pub use validate::{FieldError, Issues, MAX_TTL_SECONDS, code, spec_hash, validate};
pub use vm::{
    AutostartSpec, CloudInitSpec, CpuSpec, DiskSource, DiskSpec, FirmwareKind, FirmwareSpec,
    ImageRef, MemorySpec, NicSpec, PortForward, RunStrategy, StopSpec, VmPhase, VmSpec,
};
