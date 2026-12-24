//! Protocol rules written once. Nothing here does I/O or reads a clock.
#![allow(clippy::todo)]

mod endpoint;
mod rpc;
mod translate;

pub use endpoint::{Endpoint, EndpointIn, EndpointOut, FdToken};
pub use rpc::{Completion, Correlation, EventSource, ObservationMatcher, Rpc, RpcTranslator};
pub use translate::{
    ChannelId, Codec, CodecError, CodecIn, CodecOut, In, NativeIn, Out, StreamRecipe, TimerId,
    Translate,
};
