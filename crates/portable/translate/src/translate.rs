use std::fmt::Debug;

use berth_lower::{Lower, RuntimeView};
use berth_privd_proto::SocketFile;
use berth_types::Millis;
use berth_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, ExitInfo, Hint, StopCause, StreamKind, VmmCommand,
    VmmEvent,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// A connection to the VMM. At the start, and after every [`Out::Reconnect`], the shell dials it and
/// reports [`NativeIn::Connected`] or [`NativeIn::Closed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelId {
    Control,
    Events,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimerId(pub u32);

#[derive(Debug)]
pub enum In<'a, N> {
    /// Only while the state is known, and only when it allows the command. Streams, `Cancel` and
    /// commands for the agent never come. Every command must be answered in the end, for no other
    /// may change the state before.
    Cmd(CmdId, &'a VmmCommand),
    Native(ChannelId, NativeIn<'a, N>),
    Timer(TimerId),
}

#[derive(Debug)]
pub enum NativeIn<'a, N> {
    Connected,
    Msg(&'a N),
    /// Also when dialing failed, or when the codec could not read what came.
    Closed(CloseReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out<N> {
    Ack(CmdId, Result<Ack, BackendError>),
    /// `Observed` after every connect, before anything else.
    Event(VmmEvent),
    Native {
        channel: ChannelId,
        msg: N,
    },
    /// Replaces an earlier timer with the same id.
    Timer {
        id: TimerId,
        at: Millis,
    },
    CancelTimer(TimerId),
    /// Drop the connection if there still is one, and dial again.
    Reconnect {
        channel: ChannelId,
        after: Millis,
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
    type In: Serialize + DeserializeOwned + Clone + Debug;
    type Out: Serialize + DeserializeOwned + Clone + Debug;

    /// Keeps an unfinished message for the next call, and at most one.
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
pub type NativePlanOf<T> = <<T as Translate>::L as Lower>::Native;

/// Between berth's commands and a VMM's own protocol, for one VMM process.
pub trait Translate: Sized + 'static {
    type L: Lower;
    type Codec: Codec;

    fn attach(plan: &NativePlanOf<Self>, runtime: &RuntimeView) -> Self;
    fn handle(
        &mut self,
        now: Millis,
        input: In<'_, CodecIn<Self>>,
        out: &mut Vec<Out<CodecOut<Self>>>,
    );
    /// For `Serial` and `Vsock` streams.
    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError>;
    /// Names the cause from the exit status and the recorded hints. Also for whoever cleans up after
    /// a VMM, without a live translator.
    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause {
        exit.explain(hints)
    }
}
