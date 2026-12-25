//! A VMM in memory that behaves like a real one behind a request protocol, but runs no guest.

mod lower;
mod rpc;
mod vmm;

use berth_translate::{Endpoint, InProcess, RpcTranslator};

pub use lower::{FakeFacts, FakeLower, FakePlan, Mood};
pub use rpc::{FakeCodec, FakeEvent, FakeIn, FakeOut, FakeReply, FakeRequest, FakeRpc, FakeRun};
pub use vmm::FakeVmm;

pub type FakeTranslate = RpcTranslator<FakeRpc>;
pub type FakeEndpoint = Endpoint<FakeTranslate>;
pub type FakeMachine<V = FakeVmm> = InProcess<FakeTranslate, V>;
