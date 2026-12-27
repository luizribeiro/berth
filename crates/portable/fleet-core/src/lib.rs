//! Fleet policy is a hash chain of signed changes that every node checks for itself. Placement asks
//! the nodes, and the node that runs a VM owns its state.

mod advert;
mod backup_key;
mod chain;
mod change;
mod coordinator;
mod evidence;
mod hello;
mod invite;
mod moving;
mod passive;
mod placement;
mod record;
mod roster;
mod state;
mod system;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod vectors;

pub use advert::{AdvertFacts, NodeAdvert, PoolFacts, Unreadable};
pub use backup_key::{BackupKey, is_recipient};
pub use chain::{ChainStore, Followed, follow};
pub use change::{
    Assurance, Change, Genesis, KeyBinding, KeyEvidence, KeyGrant, KeyOwner, Origin, PassiveObject,
    Removed, RosterOp, Tombstone,
};
pub use coordinator::{
    CommitReply, Coordinator, CoordinatorIn, CoordinatorOut, Lost, MAX_ALTERNATES, OutcomeReply,
    PlacementAsk, PlacementOutcome, QUOTE_DEADLINE, QuoteReply, QuoteRequest, REPLY_DEADLINE,
    RESERVATION_TTL, Refusal, RefusalClass, Reservation, ReserveReply, ReserveRequest,
};
pub use evidence::{CallerEvidence, EvidenceUse, VerifiedCaller, verify_evidence};
pub use hello::{HelloAudience, HelloSigner, MAX_HELLO_LIFETIME, PeerHello};
pub use invite::{InviteAccept, InviteGrant, InviteKind, InviteToken, SecretBytes};
pub use moving::MoveReservation;
pub use placement::{
    Candidate, Capacity, Decision, ImageFacts, Machine, RejectedNode, Requirements, ScoredNode,
    decide, requirements, unsuitable,
};
pub use record::{HandOver, NodeAddr, NodeRecord, RelayRecord, VmRecord, claimed_twice};
pub use roster::{Admitted, Membership, Roster, RosterError};
pub use state::Authority;
pub use system::{Sources, SystemBuild, SystemRelease};
