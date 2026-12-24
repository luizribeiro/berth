//! Protocol rules written once. Nothing here does I/O or reads a clock.
#![allow(clippy::todo)]

mod endpoint;
mod rpc;
mod translate;

pub use endpoint::{Endpoint, EndpointIn, EndpointOut, FdToken};
pub use rpc::{Completion, Condition, Correlation, EventSource, Rpc, RpcTranslator, Signal};
pub use translate::{
    ChannelId, Codec, CodecError, CodecIn, CodecOut, In, NativeIn, NativePlanOf, Out, StreamRecipe,
    TimerId, Translate,
};
