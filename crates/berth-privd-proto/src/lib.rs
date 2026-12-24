//! The contract with the privileged side. Small on purpose: berth-privd parses nothing else.
#![allow(clippy::todo)]

mod frame;
mod launch;
mod reply;
mod request;

pub use frame::{FrameBuffer, FrameError, MAX_FRAME, encode};
pub use launch::{
    Arg, BundleProgram, HostForward, LaunchLimits, LaunchProcess, LaunchResource,
    LaunchResourceKind, LaunchStop, MAX_LAUNCH, NetProcess, ProcessRole, RenderedLaunch,
    SidecarRole, SlotName, SocketFile,
};
pub use reply::{
    ActiveState, ExitRecord, HostFactsRaw, HostMode, HostRefusal, HostReply, HostResult,
    RefusalKind, UnitState, VolumeReply,
};
pub use request::{AdmitImage, HostRequest, MAX_SEED, PoolId, UnitVerb, VolumeOp};

pub const PROTO: u16 = 1;
