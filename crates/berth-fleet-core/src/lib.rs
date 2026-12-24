//! Fleet policy is a hash chain of signed changes that every node checks for itself. Placement asks
//! the nodes, and the node that runs a VM owns its state.
#![allow(clippy::todo)]

mod change;
mod coordinator;
mod evidence;
mod invite;
mod placement;
mod record;
mod roster;

pub use change::{Change, Genesis, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, Origin, RosterOp};
pub use coordinator::{
    CommitReply, Coordinator, CoordinatorIn, CoordinatorOut, Lost, MAX_ALTERNATES, OutcomeReply,
    PlacementOutcome, QUOTE_DEADLINE, QuoteReply, QuoteRequest, RESERVATION_TTL, Refusal,
    RefusalClass, Reservation, ReserveReply, ReserveRequest, VmSummary,
};
pub use evidence::{CallerEvidence, LocalAttestation, WorkloadAttestation};
pub use invite::{InviteAccept, InviteGrant, InviteKind, InviteToken, SecretBytes};
pub use placement::{
    Candidate, Capacity, Decision, ImageFacts, NodeAdvert, RejectedNode, Requirements, ScoredNode,
    StorageAdvert, decide, requirements,
};
pub use record::{NodeAddr, NodeRecord, RelayRecord};
pub use roster::{Admitted, Roster, RosterError};
