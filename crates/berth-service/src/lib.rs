//! Services depend on these traits and never on each other. berthd wires them together, so a
//! service can be replaced or tested alone.

mod access;
pub mod config;
mod deps;
pub mod failpoint;
mod fleet;
mod placement;
mod storage;
mod vm;
mod workload;

pub use access::{AccessService, NamedPolicy, UnixPeer};
pub use config::{NodeConfig, Seed};
pub use deps::{Backend, Clock, Deps, Late, NodeIdentity, Services, SystemClock};
pub use fleet::{FanoutReply, FleetService, ForwardReply, ForwardRequest};
pub use placement::{Admission, PlacementService};
pub use storage::{BoxRead, ImageContent, ImageSource, ImportImage, StorageService};
pub use vm::{
    DeleteOptions, PowerOptions, PowerVerb, StreamFrame, StreamRequest, VmService, VmStream,
};
pub use workload::WorkloadService;

use berth_types::Name;

/// Conditions that every write shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// Work out the result without storing it.
    pub dry_run: bool,
    /// Take the object over from another manager.
    pub force: bool,
    /// The `If-Match` header: refuse if the object has another version.
    pub if_match: Option<String>,
    pub manager: Option<Name>,
}
