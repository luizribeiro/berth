//! Who is asking, what they may do, and the only function that decides.
#![allow(clippy::todo)]

mod authorize;
mod ceilings;
mod key;
mod lease;
mod policy;
mod principal;
mod privilege;
mod request;
mod scope;
mod signed;

pub use authorize::{
    AccessRequest, AllowReason, Demand, Denied, DenyCode, GuestExposure, Permit, SystemTask,
    Target, TargetKind, Use, authorize, check_policy_change, effective,
};
pub use ceilings::{Ceilings, NodeCeiling};
pub use key::{PublicKey, SignError, Signature, Signer, SoftwareKey};
pub use lease::{Lease, LeaseBook, Usage};
pub use policy::{
    AclSpec, DeviceSpec, GrantSpec, GroupSpec, Policy, PolicyChange, PolicyEntry, PolicyKind,
    PolicyObject, PolicySpec, ProjectSpec, RoleSpec, Subject, TokenRole, TokenSpec, UserSpec,
};
pub use principal::{OwnerChain, Principal, UserVia, WorkloadId};
pub use privilege::{BuiltinRole, Privilege, PrivilegeSet};
pub use request::{
    BodyDigest, CLOCK_SKEW, COVERED_HEADERS, HelloAudience, HelloSigner, KeyDirectory, KeyRecord,
    MAX_PROOF_LIFETIME, ObservedBody, PeerHello, ReplayCache, RequestProof, RequestTarget,
    RequestView, SignerId, verify_request,
};
pub use scope::{NodeRef, ScopePath};
pub use signed::{Signed, SignedPayload, Verified, VerifyError};
