//! QEMU q35 with UEFI firmware, every file passed as a descriptor and controlled over QMP.
#![allow(clippy::todo)]

mod lower;
#[cfg(feature = "endpoint")]
mod qmp;
#[cfg(feature = "endpoint")]
mod rpc;

pub use lower::{QemuArgv, QemuFacts, QemuLower, QemuMachine};
#[cfg(feature = "endpoint")]
pub use qmp::{QmpCodec, QmpIn, QmpOut};
#[cfg(feature = "endpoint")]
pub use rpc::QemuRpc;

#[cfg(feature = "endpoint")]
pub type QemuTranslate = berth_translate::RpcTranslator<QemuRpc>;
#[cfg(feature = "endpoint")]
pub type QemuEndpoint = berth_translate::Endpoint<QemuTranslate>;
