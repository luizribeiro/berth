use berth_agent_proto::{FromAgent, ToAgent};
use berth_api::{OpKind, Problem};
use berth_fleet_core::ImageFacts;
use berth_privd_proto::{HostRequest, HostResult};
use berth_spec::ImageRef;
use berth_types::Millis;
use berth_vmm_proto::{Ack, BackendError, VmmCommand, VmmEvent};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Host(HostRequest),
    Vmm(VmmCommand),
    Agent(ToAgent),
    EnsureImage(ImageRef),
    /// Must be durable before the next effect runs.
    Journal(StepRecord),
    Wait(Millis),
    Finish(Result<(), Problem>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SagaIn {
    Begin,
    Host(HostResult),
    VmmReply(Result<Ack, BackendError>),
    VmmEvent(VmmEvent),
    Agent(FromAgent),
    AgentLost,
    Image(Result<ImageFacts, Problem>),
    Journaled,
    Tick,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepRecord {
    pub step: String,
    pub state: StepState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StepState {
    Intent,
    Done,
    RolledBack,
}

pub trait Saga: Send {
    fn kind(&self) -> OpKind;
    fn step(&mut self, now: Millis, input: SagaIn) -> Vec<Effect>;
}
