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
    ActiveState, ConsoleLog, EXIT_VERSION, ExitError, ExitRecord, HostFactsRaw, HostMode,
    HostRefusal, HostReply, HostResult, RefusalKind, StopStep, UnitState, VolumeReply,
};
pub use request::{
    AdmitImage, ArchiveJob, ArchiveKind, CoreRequest, HostRequest, MAX_SEED, PoolId,
    StorageRequest, UnitVerb, VolumeOp,
};

/// Of the requests and the answers. Nothing in them says what it is, so any change needs a new
/// number, and berthd and berth-privd work together only if they have the same one. The hello, its
/// answer and a refusal keep their form for ever: two versions could not even say what is wrong
/// without them.
pub const PROTO: u16 = 3;
