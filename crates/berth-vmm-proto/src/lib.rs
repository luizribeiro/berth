//! Commands, events and run states of one VMM process, independent of the backend, and the frames
//! that carry them over a VM's control socket.
#![allow(clippy::todo)]

mod budget;
mod command;
mod error;
mod event;
mod exec;
mod frame;
mod message;
pub mod model;
mod state;
mod wire;

pub use budget::{BudgetMeter, GuestBudget};
pub use command::{
    Ack, AgentCommand, CmdId, CmdIds, StopMode, StreamEnd, StreamId, StreamKind, VmStats,
    VmmCommand,
};
pub use error::{BackendError, ErrorKind, NativeError, Phase, Retry};
pub use event::{AgentEvent, CloseReason, Hint, Observed, VmmEvent};
pub use exec::{ExecDecoder, ExecFrame, ExecFrameError, MAX_EXEC_PAYLOAD, encode_exec};
pub use frame::{
    Decoded, FrameDecoder, FrameError, FrameKind, HEADER_LEN, Header, MAX_BODY, MAX_FDS, Message,
    encode,
};
pub use message::{
    ClientRole, EndpointHello, FromBackend, GuestPolicy, GuestRefusal, GuestRefused, Hosting,
    MAX_PENDING, PROTO, ProtoVersion, ToBackend,
};
pub use state::{
    ExitInfo, LaunchStage, PauseReason, RunClass, RunState, StopCause, StopCauseKind, Verdict,
};
pub use wire::{MAX_AGENT_ITEMS, MAX_AGENT_TEXT, MAX_TEXT, clean};
