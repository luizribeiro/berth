//! QEMU q35 and ARM virt with UEFI firmware, every file passed as a descriptor and controlled over QMP.

mod facts;
mod lower;
#[cfg(feature = "endpoint")]
mod qmp;
mod readback;
#[cfg(feature = "endpoint")]
mod rpc;

pub use facts::{QemuFacts, QemuMachine};
pub use lower::{QemuArgv, QemuHvfLower, QemuLower};
#[cfg(feature = "endpoint")]
pub use qmp::{QmpCodec, QmpIn, QmpOut};
pub use readback::parts;
#[cfg(feature = "endpoint")]
pub use rpc::QemuRpc;

#[cfg(feature = "endpoint")]
pub type QemuTranslate = roost_translate::RpcTranslator<QemuRpc>;
#[cfg(feature = "endpoint")]
pub type QemuEndpoint = roost_translate::Endpoint<QemuTranslate>;
