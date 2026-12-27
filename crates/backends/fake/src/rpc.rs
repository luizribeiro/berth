use berth_lower::{RuntimeView, SocketFile};
use berth_translate::{
    ChannelId, Codec, CodecError, Completion, Condition, Correlation, EventSource, Rpc, Signal,
    StreamRecipe,
};
use berth_types::{DeviceSlot, GiB, Millis, SemVer};
use berth_vmm_proto::{
    Ack, BackendError, Hint, NativeError, Observed, PauseReason, RunState, StopMode, StreamKind,
    VmStats, VmmCommand,
};
use serde::{Deserialize, Serialize};

use crate::{FakeLower, FakePlan, lower::machine};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakeOut {
    pub serial: u64,
    pub request: FakeRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeRequest {
    Negotiate,
    Status,
    Continue,
    Stop,
    Reset,
    PressPower,
    Quit,
    Stats,
    /// Of the disk at this place in the plan.
    Size(usize),
    Resize(usize, GiB),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeIn {
    Greeting,
    Reply {
        serial: u64,
        result: Result<FakeReply, String>,
    },
    Event(FakeEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeReply {
    Done,
    Status { run: FakeRun, version: SemVer },
    Stats(VmStats),
    Size(GiB),
}

/// All that the VMM itself knows. Who paused it, or that somebody pressed the power button, is up to
/// the translator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeRun {
    Prelaunch,
    Running,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeEvent {
    StateChanged,
    Reset,
    Panicked,
    Shutdown,
}

/// For recorded conversations. In one process, the messages travel as they are.
#[derive(Debug, Default)]
pub struct FakeCodec {
    pending: Vec<u8>,
}

const MAX_MESSAGE: usize = 64 << 10;

impl Codec for FakeCodec {
    type In = FakeIn;
    type Out = FakeOut;

    fn decode(&mut self, bytes: &[u8], out: &mut Vec<FakeIn>) -> Result<(), CodecError> {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.pending.len() + part.len() > MAX_MESSAGE {
                return Err(CodecError::TooLarge);
            }
            self.pending.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut self.pending);
                let message = serde_json::from_slice(&line)
                    .map_err(|error| CodecError::Malformed(error.to_string()))?;
                out.push(message);
            }
        }
        Ok(())
    }

    fn encode(&mut self, msg: &FakeOut, buf: &mut Vec<u8>) {
        if let Ok(json) = serde_json::to_vec(msg) {
            buf.extend(json);
            buf.push(b'\n');
        }
    }
}

pub struct FakeRpc {
    runtime: RuntimeView,
    plan: FakePlan,
}

impl FakeRpc {
    fn disk(&self, disk: &DeviceSlot) -> Result<usize, BackendError> {
        let place = self.plan.disk(disk);
        place.ok_or_else(|| BackendError::refused(format!("this VM runs without {disk}")))
    }
}

fn request(request: FakeRequest) -> FakeOut {
    FakeOut { serial: 0, request }
}

fn reply(message: Option<&FakeIn>) -> Result<FakeReply, BackendError> {
    match message {
        Some(FakeIn::Reply { result, .. }) => result.clone().map_err(|description| {
            BackendError::native(NativeError {
                system: "fake".into(),
                class: "Refused".into(),
                description,
            })
        }),
        _ => Err(BackendError::protocol("not a reply")),
    }
}

impl Rpc for FakeRpc {
    type L = FakeLower;
    type Codec = FakeCodec;
    const EVENTS: EventSource = EventSource::Channel(ChannelId::Events);

    fn attach(plan: &FakePlan, runtime: &RuntimeView) -> Self {
        Self {
            runtime: *runtime,
            plan: plan.clone(),
        }
    }

    fn correlate(msg: &FakeIn) -> Correlation {
        match msg {
            FakeIn::Greeting => Correlation::Greeting,
            FakeIn::Reply { serial, .. } => Correlation::Reply(Some(*serial)),
            FakeIn::Event(_) => Correlation::Event,
        }
    }

    fn stamp(request: &mut FakeOut, serial: u64) {
        request.serial = serial;
    }

    fn handshake(&self) -> Vec<FakeOut> {
        vec![request(FakeRequest::Negotiate)]
    }

    fn observe(&self) -> Vec<FakeOut> {
        vec![request(FakeRequest::Status)]
    }

    fn fold_observed(&self, replies: &[FakeIn]) -> Result<Observed, BackendError> {
        let FakeReply::Status { run, version } = reply(replies.first())? else {
            return Err(BackendError::protocol("not a status"));
        };
        let run = match run {
            FakeRun::Prelaunch => RunState::Created,
            FakeRun::Running => RunState::Running,
            FakeRun::Paused => RunState::Paused {
                reason: PauseReason::User,
            },
        };
        Ok(Observed {
            vmm_version: Some(version),
            machine: Some(machine()),
            devices: self.plan.devices(),
            ..Observed::new(run, self.runtime.incarnation)
        })
    }

    fn command(&mut self, cmd: &VmmCommand) -> Result<Vec<FakeOut>, BackendError> {
        let requests: &[FakeRequest] = match cmd {
            VmmCommand::Bringup | VmmCommand::Resume => &[FakeRequest::Continue],
            VmmCommand::Pause => &[FakeRequest::Stop],
            VmmCommand::Reset => &[FakeRequest::Reset, FakeRequest::Continue],
            VmmCommand::Stop(StopMode::Acpi) => &[FakeRequest::PressPower],
            VmmCommand::Stop(StopMode::Quit) => &[FakeRequest::Quit],
            VmmCommand::QueryStats => &[FakeRequest::Stats],
            VmmCommand::GrowDisk { disk, .. } => &[FakeRequest::Size(self.disk(disk)?)],
            other => return Err(BackendError::bug(format!("no request for {other:?}"))),
        };
        Ok(requests.iter().copied().map(request).collect())
    }

    fn complete(
        &mut self,
        cmd: &VmmCommand,
        replies: &[FakeIn],
    ) -> Result<Completion<Self>, BackendError> {
        let mut last = FakeReply::Done;
        for message in replies {
            last = reply(Some(message))?;
        }
        Ok(match (cmd, last) {
            (VmmCommand::Bringup, _) => Completion::Done(Ack::BroughtUp),
            (VmmCommand::Stop(StopMode::Quit), _) => Completion::Await {
                until: Condition::ControlClosed,
                within: Millis(5_000),
                then: Ack::Done,
            },
            (VmmCommand::QueryStats, FakeReply::Stats(stats)) => {
                Completion::Done(Ack::Stats(stats))
            }
            (VmmCommand::GrowDisk { size, .. }, FakeReply::Size(now)) if now >= *size => {
                Completion::Done(Ack::NoChange)
            }
            (VmmCommand::GrowDisk { disk, size }, FakeReply::Size(_)) => {
                let resize = FakeRequest::Resize(self.disk(disk)?, *size);
                Completion::Then(vec![request(resize)])
            }
            (VmmCommand::QueryStats, _) => return Err(BackendError::protocol("not statistics")),
            _ => Completion::Done(Ack::Done),
        })
    }

    fn stream(&self, kind: &StreamKind) -> Result<StreamRecipe, BackendError> {
        match kind {
            StreamKind::Serial { .. } => Ok(StreamRecipe::Connect {
                socket: SocketFile::Serial,
            }),
            StreamKind::Vsock { port } => Ok(StreamRecipe::HybridVsock {
                socket: SocketFile::VsockBase,
                port: *port,
            }),
            _ => Err(BackendError::bug("not a stream of the VMM")),
        }
    }

    fn event(&mut self, msg: &FakeIn) -> Option<Signal> {
        let FakeIn::Event(event) = msg else {
            return None;
        };
        Some(match event {
            FakeEvent::StateChanged => Signal::StateChanged,
            FakeEvent::Reset => Signal::Hint(Hint::Reset {
                guest_initiated: true,
            }),
            FakeEvent::Panicked => Signal::Hint(Hint::GuestPanicked { info: None }),
            FakeEvent::Shutdown => Signal::Hint(Hint::GuestShutdown {
                guest_initiated: true,
                reason: None,
            }),
        })
    }
}
