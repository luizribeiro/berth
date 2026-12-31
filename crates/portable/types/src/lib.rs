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

#[cfg(feature = "schema")]
#[doc(hidden)]
pub use schemars;

// Exported macros expand in callers whose Cargo features are independent of ours.
#[doc(hidden)]
#[cfg(feature = "schema")]
#[macro_export]
macro_rules! schema_impl {
    ($type:ty => $($body:tt)*) => {
        impl $crate::schemars::JsonSchema for $type { $($body)* }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "schema"))]
#[macro_export]
macro_rules! schema_impl {
    ($($tokens:tt)*) => {};
}

pub use digest::{Blake3, Bytes64, RuntimeId, Sha256};
pub use error::ParseError;
pub use exec::{ExecRequest, PtySize, StreamChannel, StreamControl};
pub use guest::{
    AgentHello, GuestActivity, GuestMetadata, GuestProcess, GuestReport, NicReport,
    ProcessSnapshot, VmUse,
};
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
    ARM_VIRT_FLASH_BANK_BYTES, Arch, Autostart, BackendId, DeviceSlot, ImageFormat, MachineType,
    SemVer, SlotName, StorageCapability, VZ_EFI_VARIABLE_STORE_BYTES, X86_OVMF_VARS_BYTES,
};
pub use settings::{
    AgentDefaults, AgentInstall, AgentLimits, BackupRoot, CutBy, FieldOrigin, HowTaken, LogLevel,
    MAX_EPHEMERAL_SECONDS, MAX_GRACEFUL_SECONDS, MAX_SHUTDOWN_SECONDS, MIN_IDLE_TIMEOUT_SECONDS,
    MIN_MEMORY, NoHardEnd, OnExpire, Origins, PerNodeLimits, Reach, SHUTDOWN_SECONDS,
    SettingLimits, SettingOrigin, StopDefaults, USUAL_CPU_WEIGHT, VmDefaults, VmLimits,
};
pub use units::{Epoch, Generation, GiB, MiB, Millis, UnixMillis, time_text};

pub fn all_zero(bytes: &[u8]) -> bool {
    static ZERO_PAGE: [u8; 4096] = [0; 4096];
    bytes
        .chunks(ZERO_PAGE.len())
        .all(|chunk| chunk == &ZERO_PAGE[..chunk.len()])
}

#[cfg(test)]
mod tests {
    use super::all_zero;

    #[test]
    fn all_zero_handles_small_slices_and_page_boundaries() {
        assert!(all_zero(&[]));
        assert!(all_zero(&[0; 7]));
        assert!(!all_zero(&[0, 1, 0]));

        let mut bytes = [0; 2 * 4096 + 7];
        assert!(all_zero(&bytes));
        for offset in [4095, 4096, bytes.len() - 1] {
            bytes[offset] = 1;
            assert!(!all_zero(&bytes));
            bytes[offset] = 0;
        }
    }
}
