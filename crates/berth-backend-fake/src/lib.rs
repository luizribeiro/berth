//! A VMM in memory that behaves like a real one behind a request protocol, but runs no guest.

mod lower;
mod rpc;

use berth_translate::{Endpoint, RpcTranslator};

pub use lower::{FakeLower, FakePlan, Mood};
pub use rpc::{FakeCodec, FakeEvent, FakeIn, FakeOut, FakeReply, FakeRequest, FakeRpc, FakeRun};

pub type FakeTranslate = RpcTranslator<FakeRpc>;
pub type FakeEndpoint = Endpoint<FakeTranslate>;
