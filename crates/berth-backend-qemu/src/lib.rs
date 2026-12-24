//! QEMU q35 with UEFI firmware, every file passed as a descriptor and controlled over QMP.
#![allow(clippy::todo)]

mod lower;
mod qmp;
mod rpc;

use berth_translate::{Endpoint, RpcTranslator};

pub use lower::{QemuArgv, QemuFacts, QemuLower, QemuMachine};
pub use qmp::{QmpCodec, QmpIn, QmpOut};
pub use rpc::QemuRpc;

pub type QemuTranslate = RpcTranslator<QemuRpc>;
pub type QemuEndpoint = Endpoint<QemuTranslate>;
