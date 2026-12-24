use berth_lower::RuntimeView;
use berth_translate::{ChannelId, Completion, Correlation, EventSource, Rpc, Signal, StreamRecipe};
use berth_vmm_proto::{BackendError, Observed, StreamKind, VmmCommand};

use crate::{QemuArgv, QemuLower, QmpCodec, QmpIn, QmpOut};

pub struct QemuRpc {
    runtime: RuntimeView,
}

impl QemuRpc {
    pub const fn runtime(&self) -> &RuntimeView {
        &self.runtime
    }
}

impl Rpc for QemuRpc {
    type L = QemuLower;
    type Codec = QmpCodec;
    const EVENTS: EventSource = EventSource::Channel(ChannelId::Events);

    fn attach(_plan: &QemuArgv, runtime: &RuntimeView) -> Self {
        Self { runtime: *runtime }
    }

    fn correlate(msg: &QmpIn) -> Correlation {
        match msg {
            QmpIn::Greeting { .. } => Correlation::Greeting,
            QmpIn::Return { id, .. } | QmpIn::Error { id, .. } => Correlation::Reply(*id),
            QmpIn::Event { .. } => Correlation::Event,
        }
    }

    fn stamp(request: &mut QmpOut, serial: u64) {
        request.id = serial;
    }

    fn handshake(&self) -> Vec<QmpOut> {
        todo!()
    }

    fn observe(&self) -> Vec<QmpOut> {
        todo!()
    }

    fn fold_observed(&self, _replies: &[QmpIn]) -> Result<Observed, BackendError> {
        todo!()
    }

    fn command(&mut self, _cmd: &VmmCommand) -> Result<Vec<QmpOut>, BackendError> {
        todo!()
    }

    fn stream(&self, _kind: &StreamKind) -> Result<StreamRecipe, BackendError> {
        todo!()
    }

    fn complete(
        &mut self,
        _cmd: &VmmCommand,
        _replies: &[QmpIn],
    ) -> Result<Completion<Self>, BackendError> {
        todo!()
    }

    fn event(&mut self, _msg: &QmpIn) -> Option<Signal> {
        todo!()
    }
}
