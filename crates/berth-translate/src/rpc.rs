use std::{collections::BTreeMap, marker::PhantomData};

use berth_lower::{Lower, RuntimeView};
use berth_types::Millis;
use berth_vmm_proto::{
    Ack, BackendError, CmdId, ExitInfo, Hint, Observed, RunClass, StopCause, StreamKind,
    VmmCommand, VmmEvent,
};

use crate::{ChannelId, Codec, In, Out, StreamRecipe, Translate};

type NativeOf<R> = <<R as Rpc>::Codec as Codec>::In;
type RequestOf<R> = <<R as Rpc>::Codec as Codec>::Out;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventSource {
    Channel(ChannelId),
    Poll { every: Millis },
    InBand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Correlation {
    Reply(Option<u64>),
    Event,
    Greeting,
}

/// A backend whose VMM answers requests. [`RpcTranslator`] adds correlation, polling and deadlines.
pub trait Rpc: Sized + 'static {
    type L: Lower;
    type Codec: Codec;
    const EVENTS: EventSource;

    fn attach(plan: &<Self::L as Lower>::Native, runtime: &RuntimeView) -> Self;
    fn correlate(msg: &NativeOf<Self>) -> Correlation;
    /// Sent once per connection before anything else.
    fn handshake(&self) -> Vec<RequestOf<Self>>;
    fn bringup(&self) -> Vec<RequestOf<Self>>;
    /// Queries whose replies build an [`Observed`].
    fn observe(&self) -> Vec<RequestOf<Self>>;
    fn fold_observed(&self, replies: &[NativeOf<Self>]) -> Result<Observed, BackendError>;
    fn command(&mut self, cmd: &VmmCommand) -> Result<Vec<RequestOf<Self>>, BackendError>;
    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError>;
    fn complete(
        &mut self,
        cmd: &VmmCommand,
        replies: &[NativeOf<Self>],
    ) -> Result<Completion<Self>, BackendError>;
    fn event(&mut self, msg: &NativeOf<Self>) -> Option<VmmEvent>;
    /// For polled backends: the events that explain the change.
    fn diff(&mut self, before: &Observed, now: &Observed) -> Vec<VmmEvent>;
    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause;
}

/// A reply is often not completion: an ACPI shutdown only presses the button.
pub enum Completion<R: Rpc> {
    Done(Ack),
    Await {
        until: ObservationMatcher,
        deadline: Millis,
        then: Ack,
    },
    Then(Vec<RequestOf<R>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObservationMatcher {
    Run(RunClass),
    ControlClosed,
}

/// Implements [`Translate`] for every [`Rpc`] backend.
pub struct RpcTranslator<R: Rpc> {
    rpc: R,
    pending: BTreeMap<CmdId, PendingCmd>,
    observed: Option<Observed>,
    _native: PhantomData<fn() -> NativeOf<R>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCmd {
    command: VmmCommand,
    deadline: Millis,
}

impl<R: Rpc> RpcTranslator<R> {
    pub fn rpc(&self) -> &R {
        &self.rpc
    }

    pub fn observed(&self) -> Option<&Observed> {
        self.observed.as_ref()
    }

    /// The earliest deadline among commands that wait for completion.
    pub fn next_deadline(&self) -> Option<Millis> {
        self.pending.values().map(|cmd| cmd.deadline).min()
    }

    pub fn is_pending(&self, command: &VmmCommand) -> bool {
        self.pending.values().any(|cmd| &cmd.command == command)
    }
}

impl<R: Rpc> Translate for RpcTranslator<R> {
    type L = R::L;
    type Codec = R::Codec;

    fn attach(plan: &<R::L as Lower>::Native, runtime: &RuntimeView) -> Self {
        Self {
            rpc: R::attach(plan, runtime),
            pending: BTreeMap::new(),
            observed: None,
            _native: PhantomData,
        }
    }

    fn handle(
        &mut self,
        _now: Millis,
        _input: In<'_, NativeOf<R>>,
        _out: &mut Vec<Out<RequestOf<R>>>,
    ) {
        todo!()
    }

    fn stop_cause(exit: &ExitInfo, hints: &[Hint]) -> StopCause {
        R::stop_cause(exit, hints)
    }
}
