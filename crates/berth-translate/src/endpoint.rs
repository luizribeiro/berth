use std::collections::BTreeMap;

use berth_lower::{Lower, RuntimeView};
use berth_types::Millis;
use berth_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, FromBackend, Hint, StreamId, ToBackend,
};

use crate::{ChannelId, CodecIn, CodecOut, NativeIn, StreamRecipe, TimerId, Translate};

/// A descriptor the shell holds; the core only passes the token around.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FdToken(pub u32);

#[derive(Debug)]
pub enum EndpointIn<'a, N> {
    Attached,
    Detached,
    Frame(&'a ToBackend),
    Native(ChannelId, NativeIn<'a, N>),
    Dialed(StreamId, Result<FdToken, CloseReason>),
    Timer(TimerId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointOut<N> {
    Frame(Box<FromBackend>, Vec<FdToken>),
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
    /// Appended to the VM's hint log, so the stop cause survives without berthd.
    RecordHint(Hint),
}

/// Handshake, command idempotency, epochs, sequence numbers, `Observed` first, one `Exited`.
pub struct Endpoint<T: Translate> {
    translator: T,
    runtime: RuntimeView,
    replies: BTreeMap<CmdId, Result<Ack, BackendError>>,
}

impl<T: Translate> Endpoint<T> {
    /// Older replies are forgotten; a controller never repeats a command id that old.
    pub const MAX_REPLIES: usize = 1024;

    pub fn new(plan: &<T::L as Lower>::Native, runtime: &RuntimeView) -> Self {
        Self {
            translator: T::attach(plan, runtime),
            runtime: runtime.clone(),
            replies: BTreeMap::new(),
        }
    }

    pub fn translator(&self) -> &T {
        &self.translator
    }

    pub fn runtime(&self) -> &RuntimeView {
        &self.runtime
    }

    pub fn reply(&self, id: CmdId) -> Option<&Result<Ack, BackendError>> {
        self.replies.get(&id)
    }

    pub fn handle(
        &mut self,
        _now: Millis,
        _input: EndpointIn<'_, CodecIn<T>>,
        _out: &mut Vec<EndpointOut<CodecOut<T>>>,
    ) {
        todo!()
    }

    pub fn poll_timeout(&self) -> Option<Millis> {
        todo!()
    }
}
