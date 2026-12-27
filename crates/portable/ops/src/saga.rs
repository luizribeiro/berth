use roost_api::{OpKind, Problem, ProblemCode};
use roost_fleet_core::ImageFacts;
use roost_privd_proto::{
    HostRefusal, HostRequest, HostResult, RefusalKind, RenderedLaunch, VolumeOp,
};
use roost_spec::ImageRef;
use roost_types::Millis;
use roost_vmm_proto::{Ack, AgentRefusal, BackendError, ErrorKind, VmmCommand, VmmEvent};
use serde::{Deserialize, Serialize};

/// What the caller must do. Each is answered by the [`SagaIn`] named with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// [`SagaIn::Host`].
    Host(HostRequest),
    /// [`SagaIn::VmmReply`].
    Vmm(VmmCommand),
    /// Pulls the image unless this node has it. [`SagaIn::Image`].
    EnsureImage(ImageRef),
    /// The rest of the plan depends on the images, which may not be here when an operation is
    /// accepted. [`SagaIn::Rendered`].
    Render(Vec<ImageFacts>),
    /// Must be durable before the next effect runs. [`SagaIn::Journaled`].
    Journal(StepRecord),
    /// [`SagaIn::Tick`].
    Wait(Millis),
    /// [`SagaIn::Errand`].
    Errand(Errand),
    /// Nothing follows.
    Finish(Result<(), Problem>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SagaIn {
    Begin,
    Host(HostResult),
    VmmReply(Result<Ack, BackendError>),
    /// May come at any time.
    VmmEvent(VmmEvent),
    Image(Result<ImageFacts, Problem>),
    Rendered(Result<Rendered, Problem>),
    Journaled,
    Tick,
    Errand(Result<(), Problem>),
}

/// What another service of the node does for an operation, which says with what. Each must be safe to
/// repeat, because a crash may hide its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errand {
    /// Stores what the disks have. This is no backup yet.
    Take,
    /// Reads all of that again. If it is right, there is a backup.
    Check,
    /// Removes what is left of a backup that did not work out.
    GiveUp,
    /// Writes the content of a backup to the new volumes.
    Fill,
    /// Gives the disks that the VM had to its project.
    Keep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub volumes: Vec<VolumeOp>,
    pub launch: Box<RenderedLaunch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRecord {
    pub step: String,
    pub state: StepState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StepState {
    Intent,
    Done,
    /// Comes before anything is rolled back, so the reason survives a crash.
    Failed(Problem),
    RolledBack,
}

pub trait Saga: Send {
    fn kind(&self) -> OpKind;
    fn step(&mut self, now: Millis, input: SagaIn) -> Vec<Effect>;
}

/// What to tell a user when the host refuses something that roostd asked for.
pub fn host_problem(refusal: HostRefusal) -> Problem {
    let code = match refusal.kind {
        RefusalKind::Unsupported => ProblemCode::Unsupported,
        RefusalKind::NoSpace => ProblemCode::NoCapacity,
        RefusalKind::Busy | RefusalKind::Exists | RefusalKind::NotOwned => ProblemCode::Conflict,
        RefusalKind::DigestMismatch => ProblemCode::Unprocessable,
        RefusalKind::Missing
        | RefusalKind::Invalid
        | RefusalKind::WrongInstance
        | RefusalKind::Io
        | RefusalKind::Internal => ProblemCode::Internal,
    };
    Problem::new(code, refusal.message)
}

/// What to tell a user when the VMM of a VM does not do what it was told.
pub fn vmm_problem(error: BackendError) -> Problem {
    let code = match error.kind {
        ErrorKind::Conflict { .. } | ErrorKind::Busy { .. } | ErrorKind::VmmExited(_) => {
            ProblemCode::Conflict
        }
        ErrorKind::Rejected(rejections) => return rejections.into(),
        ErrorKind::Unsupported(_) | ErrorKind::Unavailable { .. } => ProblemCode::Unsupported,
        ErrorKind::Refused => ProblemCode::Unprocessable,
        ErrorKind::AgentRefused(refusal) => match refusal {
            AgentRefusal::NotFound => ProblemCode::GuestNotFound,
            AgentRefusal::NotAllowed => ProblemCode::GuestNotAllowed,
            AgentRefusal::Other => ProblemCode::GuestRefused,
        },
        ErrorKind::Timeout(_) => ProblemCode::Timeout,
        ErrorKind::GuestUnresponsive => ProblemCode::AgentUnavailable,
        ErrorKind::ResourceExhausted(_) | ErrorKind::ControlLost | ErrorKind::Indeterminate => {
            ProblemCode::Unavailable
        }
        _ => ProblemCode::Internal,
    };
    Problem::new(code, error.message)
}
