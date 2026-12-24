use std::fmt::Debug;

use berth_lower::{Lower, RuntimeView};
use berth_privd_proto::SocketFile;
use berth_types::Millis;
use berth_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, ExitInfo, Hint, StopCause, StreamId, VmmCommand,
    VmmEvent,
};
use serde::{Serialize, de::DeserializeOwned};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChannelId {
    Control,
    Events,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimerId(pub u32);

#[derive(Debug)]
pub enum In<'a, N> {
    Cmd(CmdId, &'a VmmCommand),
    Native(ChannelId, NativeIn<'a, N>),
    Timer(TimerId),
    /// The shell finished a [`StreamRecipe`].
    Dialed(StreamId, Result<(), CloseReason>),
}

#[derive(Debug)]
pub enum NativeIn<'a, N> {
    Connected,
    Msg(&'a N),
    Closed(CloseReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out<N> {
    Ack(CmdId, Result<Ack, BackendError>),
    Event(VmmEvent),
    Native {
        channel: ChannelId,
        msg: N,
    },
    Timer {
        id: TimerId,
        at: Millis,
    },
    CancelTimer(TimerId),
    Reconnect {
        channel: ChannelId,
        after: Millis,
    },
    Dial {
        stream: StreamId,
        recipe: StreamRecipe,
    },
}

/// How the shell obtains the descriptor for a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamRecipe {
    Connect {
        socket: SocketFile,
    },
    /// Connect, write `CONNECT <port>\n`, expect `OK <n>\n`.
    HybridVsock {
        socket: SocketFile,
        port: u32,
    },
}

pub trait Codec: Default {
    type In: Serialize + DeserializeOwned + Debug;
    type Out: Serialize + DeserializeOwned + Debug;

    fn decode(&mut self, bytes: &[u8], out: &mut Vec<Self::In>) -> Result<(), CodecError>;
    fn encode(&mut self, msg: &Self::Out, buf: &mut Vec<u8>);
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("a native message is too large")]
    TooLarge,
    #[error("a native message is malformed: {0}")]
    Malformed(String),
}

pub type CodecIn<T> = <<T as Translate>::Codec as Codec>::In;
pub type CodecOut<T> = <<T as Translate>::Codec as Codec>::Out;

pub trait Translate: Sized + 'static {
    type L: Lower;
    type Codec: Codec;

    fn attach(plan: &<Self::L as Lower>::Native, runtime: &RuntimeView) -> Self;
    fn handle(
        &mut self,
        now: Millis,
        input: In<'_, CodecIn<Self>>,
        out: &mut Vec<Out<CodecOut<Self>>>,
    );
    /// Names the cause from the exit status and the recorded hints, without a live translator.
    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause;
}
