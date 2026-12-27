//! Portable building blocks: no I/O, no clock, no randomness.

mod digest;
mod error;
mod exec;
mod guest;
mod ids;
mod keyed;
mod manager;
mod names;
mod net;
mod overcommit;
mod platform;
mod settings;
pub mod text;
mod units;

pub use digest::{Blake3, Bytes64, RuntimeId, Sha256};
pub use error::ParseError;
pub use exec::{ExecRequest, PtySize, StreamChannel, StreamControl};
pub use guest::{AgentHello, GuestMetadata, GuestProcess, GuestReport, NicReport, ProcessSnapshot};
pub use ids::{
    BackupId, DeviceId, FleetId, Incarnation, InviteId, LeaseId, NodeId, ObjectId, OperationId,
    ReservationId, SeriesId, TokenId, UniqueName, VmId, VmRef, VolumeId, VolumeRef,
};
pub use manager::Manager;
pub use names::{
    DEFAULT_PROJECT, InstanceName, LabelKey, LabelValue, Labels, LoginName, Name, NetworkName,
};
pub use net::{Mac, PciAddr, Protocol};
pub use overcommit::Overcommit;
pub use platform::{
    ARM_VIRT_FLASH_BANK_BYTES, Arch, Autostart, DeviceSlot, ImageFormat, MachineType, SemVer,
    StorageCapability, VZ_EFI_VARIABLE_STORE_BYTES, X86_OVMF_VARS_BYTES,
};
pub use settings::{
    AgentDefaults, AgentInstall, AgentLimits, BackupRoot, CutBy, FieldOrigin, HowTaken, LogLevel,
    MAX_GRACEFUL_SECONDS, MAX_SHUTDOWN_SECONDS, OnExpire, Origins, PerNodeLimits, Reach,
    SHUTDOWN_SECONDS, SettingLimits, SettingOrigin, StopDefaults, USUAL_CPU_WEIGHT, VmDefaults,
    VmLimits,
};
pub use units::{Epoch, Generation, GiB, MiB, Millis, UnixMillis, time_text};
