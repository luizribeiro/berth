//! Commands, events and run states of one VMM process, independent of the backend, and the frames
//! that carry them over a VM's control socket.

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
    Ack, AgentCommand, CmdId, CmdIds, StopMode, StreamId, StreamKind, VmStats, VmmCommand,
};
pub use error::{AgentRefusal, BackendError, ErrorKind, NativeError, Phase, Retry};
pub use event::{AgentEvent, CloseReason, Hint, Observed, PortEvent, VmmEvent};
pub use exec::{ExecDecoder, ExecFrame, ExecFrameError, MAX_EXEC_PAYLOAD, encode_exec};
pub use frame::{
    Decoded, FrameDecoder, FrameError, FrameKind, HEADER_LEN, Header, MAX_BODY, Message, encode,
};
pub use message::{
    ClientRole, EndpointHello, Fetch, FromBackend, GuestPolicy, GuestRefusal, GuestRefused,
    Hosting, MAX_PENDING, PROTO, ProtoVersion, ToBackend,
};
pub use state::{
    ExitInfo, LaunchStage, PauseReason, RunClass, RunState, StopCause, StopCauseKind, Verdict,
};
pub use wire::{MAX_AGENT_ITEMS, MAX_AGENT_TEXT, MAX_ITEMS, MAX_TEXT, clean};
