//! QEMU q35 with UEFI firmware, every file passed as a descriptor and controlled over QMP.
#![cfg_attr(feature = "endpoint", allow(clippy::todo))]

mod facts;
mod lower;
#[cfg(feature = "endpoint")]
mod qmp;
mod readback;
#[cfg(feature = "endpoint")]
mod rpc;

pub use facts::{QemuFacts, QemuMachine};
pub use lower::{QemuArgv, QemuLower};
#[cfg(feature = "endpoint")]
pub use qmp::{QmpCodec, QmpIn, QmpOut};
#[cfg(feature = "endpoint")]
pub use rpc::QemuRpc;

#[cfg(feature = "endpoint")]
pub type QemuTranslate = berth_translate::RpcTranslator<QemuRpc>;
#[cfg(feature = "endpoint")]
pub type QemuEndpoint = berth_translate::Endpoint<QemuTranslate>;
