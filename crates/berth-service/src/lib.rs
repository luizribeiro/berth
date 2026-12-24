//! Services depend on these traits and never on each other. berthd wires them together, so a
//! service can be replaced or tested alone.
//!
//! A method that takes a [`berth_auth::Permit`] begins with `permit.require(<op>)` and reads the
//! object that it is about from the permit, see [`About`]. So what was checked is what is used.

mod about;
mod access;
pub mod config;
mod deps;
pub mod failpoint;
mod fleet;
mod needs;
mod placement;
mod storage;
mod vm;
mod workload;

pub use about::About;
pub use access::{AccessService, NamedPolicy, PolicyVerb, UnixPeer, policy_op};
pub use config::{NodeConfig, Seed};
pub use deps::{Backend, Clock, Deps, Late, NodeIdentity, Services, SystemClock};
pub use fleet::{FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest};
pub use needs::{Ask, Needs};
pub use placement::{Admission, ManagedBinding, PlacementService};
pub use storage::{
    BoxRead, ImageContent, ImageSource, ImportImage, KeptVolume, StorageService, VolumeBase,
};
pub use vm::{
    DeleteOptions, PowerOptions, PowerVerb, StreamFrame, StreamRequest, VmService, VmStream,
};
pub use workload::{GuestRefusals, WorkloadService};

use berth_types::Name;

/// Conditions that every write shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// Work out the result without storing it.
    pub dry_run: bool,
    /// Take the object over from another manager.
    pub force: bool,
    /// Take the object over if it has no manager.
    pub adopt: bool,
    /// Only remove the manager.
    pub release: bool,
    /// The `If-Match` header: refuse if the object has another version.
    pub if_match: Option<String>,
    pub manager: Option<Name>,
}
