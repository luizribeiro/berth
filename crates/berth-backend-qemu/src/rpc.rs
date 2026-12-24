use berth_lower::RuntimeView;
use berth_translate::{ChannelId, Completion, Correlation, EventSource, Rpc, StreamRecipe};
use berth_vmm_proto::{
    BackendError, ExitInfo, Hint, Observed, StopCause, StreamKind, VmmCommand, VmmEvent,
};

use crate::{QemuArgv, QemuLower, QmpCodec, QmpIn, QmpOut};

pub struct QemuRpc {
    runtime: RuntimeView,
}

impl QemuRpc {
    pub fn runtime(&self) -> &RuntimeView {
        &self.runtime
    }
}

impl Rpc for QemuRpc {
    type L = QemuLower;
    type Codec = QmpCodec;
    const EVENTS: EventSource = EventSource::Channel(ChannelId::Events);

    fn attach(_plan: &QemuArgv, runtime: &RuntimeView) -> Self {
        Self {
            runtime: runtime.clone(),
        }
    }

    fn correlate(msg: &QmpIn) -> Correlation {
        match msg {
            QmpIn::Greeting { .. } => Correlation::Greeting,
            QmpIn::Return { id, .. } | QmpIn::Error { id, .. } => Correlation::Reply(*id),
            QmpIn::Event { .. } => Correlation::Event,
        }
    }

    fn handshake(&self) -> Vec<QmpOut> {
        todo!()
    }

    fn bringup(&self) -> Vec<QmpOut> {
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

    fn event(&mut self, _msg: &QmpIn) -> Option<VmmEvent> {
        todo!()
    }

    fn diff(&mut self, _before: &Observed, _now: &Observed) -> Vec<VmmEvent> {
        Vec::new()
    }

    fn stop_cause(_exit: &ExitInfo, _hints: &[Hint]) -> StopCause {
        todo!()
    }
}
