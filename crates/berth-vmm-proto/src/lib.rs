//! Commands, events and run states of a VMM instance, independent of the backend.
#![allow(clippy::todo)]

mod command;
mod error;
mod event;
mod frame;
mod message;
pub mod model;
mod state;

pub use command::{
    Ack, AgentCommand, CmdId, StopMode, StreamEnd, StreamId, StreamKind, VmStats, VmmCommand,
};
pub use error::{BackendError, ErrorKind, NativeError, Phase, Retry};
pub use event::{AgentEvent, CloseReason, Hint, MAX_AGENT_STRING, Observed, VmmEvent};
pub use frame::{
    Decoded, FrameDecoder, FrameError, FrameKind, HEADER_LEN, Header, MAX_BODY, encode,
};
pub use message::{
    BackendBuild, FromBackend, GuestRefusal, Hosting, InstanceId, PROTO, ProtoVersion, ToBackend,
    VmSummary,
};
pub use state::{ExitInfo, LaunchStage, PauseReason, RunClass, RunState, StopCause};
