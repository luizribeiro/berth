//! Protocol rules written once. Nothing here does I/O or reads a clock.

pub mod campaign;
mod endpoint;
mod in_process;
mod rpc;
pub mod transcript;
mod translate;

pub use endpoint::{
    AgentCall, Endpoint, EndpointIn, EndpointInfo, EndpointOut, FdToken, SessionId,
};
pub use in_process::{Happening, InProcess, Vmm};
pub use rpc::{Completion, Condition, Correlation, EventSource, Rpc, RpcTranslator, Signal};
pub use translate::{
    ChannelId, Codec, CodecError, CodecIn, CodecOut, In, NativeIn, NativePlanOf, Out, StreamRecipe,
    TimerId, Translate,
};
