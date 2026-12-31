//! What a VM should be: the user's spec, its resolved form, and the identity the guest sees.

mod abi;
mod cpu;
mod in_force;
mod lifetime;
mod limits;
mod merge;
mod needs;
mod placement;
mod resolve;
mod resolved;
mod validate;
mod vm;

pub use abi::{AbiPin, FirmwareAbi, GuestAbi, PciDevice};
pub use cpu::{CpuModel, CpuModelName};
pub use in_force::{InForce, in_force};
pub use lifetime::{Lifetime, write_out};
pub use limits::{
    Share, ShareLimit, VmSize, grown_over_limit, if_not_persistent, lifetime_within, limits_of,
    limits_of_move, over_limit, strictest, validate_limits,
};
pub use merge::merge;
pub use placement::{PlacementPrefer, PlacementRequire, PlacementSpec, PlacementTarget, Strategy};
use resolve::path;
pub use resolve::{
    Asker, CompleteSpec, Completed, Level, SpecChange, built_in, drop_unusable, resolve, rewrite,
    validate_defaults,
};
pub use resolved::{
    GuestIdentity, ResolvedDisk, ResolvedForward, ResolvedNic, ResolvedVmSpec, SEED_SERIAL, mint,
    mint_copy, mint_with_cards,
};
pub use roost_auth::DelegateSpec;
pub use roost_types::MAX_EPHEMERAL_SECONDS;
use validate::canonical_json;
pub use validate::{
    FieldError, Issues, MAX_CLOUD_INIT_TEXT, MAX_TTL_SECONDS, code, spec_hash, validate,
};
pub use vm::{
    AgentSpec, AutostartSpec, CloudInitSpec, CpuSpec, DiskSource, DiskSpec, FirmwareKind,
    FirmwareSpec, ImageRef, MemorySpec, NicSpec, PortForward, RunStrategy, StopSpec, VmPhase,
    VmSpec,
};
