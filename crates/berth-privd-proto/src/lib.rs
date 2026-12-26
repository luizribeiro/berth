//! The contract with the privileged side. Small on purpose: berth-privd parses nothing else.

mod check;
mod frame;
mod launch;
mod reply;
mod request;

pub use check::{LAUNCH_VERSION, LaunchError, MAX_GRACEFUL, MAX_LAUNCH};
pub use frame::{FrameBuffer, FrameError, MAX_FRAME, encode};
pub use launch::{
    Arg, BundleProgram, HostForward, LaunchLimits, LaunchProcess, LaunchResource,
    LaunchResourceKind, LaunchStop, NetProcess, ProcessRole, RenderedLaunch, SidecarRole, SlotName,
    SocketFile, VolumeFormat,
};
pub use reply::{
    ActiveState, EXIT_VERSION, ExitError, ExitRecord, HostFactsRaw, HostMode, HostRefusal,
    HostReply, HostResult, RefusalKind, StopStep, UnitState, VolumeReply,
};
pub use request::{
    AdmitImage, CoreRequest, HostRequest, MAX_SEED, PoolId, StorageRequest, UnitVerb, VolumeOp,
};

pub const PROTO: u16 = 1;
