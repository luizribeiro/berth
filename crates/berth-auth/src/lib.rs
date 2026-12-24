//! Who is asking, what they may do, and the only function that decides.
#![allow(clippy::todo)]

mod authorize;
mod ceilings;
mod key;
mod lease;
mod node;
mod policy;
mod principal;
mod privilege;
mod request;
mod scope;
mod signed;
mod target;
#[cfg(test)]
mod testing;

pub use authorize::{
    AccessRequest, AllowReason, AuthContext, Demand, Denied, DenyCode, GuestExposure, ObjectRef,
    Permit, SystemAuthority, SystemTask, Target, TargetKind, Use, VmClassTag, authorize,
    check_policy_change, effective,
};
pub use ceilings::{Ceilings, DelegateSpec, NodeCeiling};
pub use key::{PublicKey, SignError, Signature, Signer, SoftwareKey};
pub use lease::{Lease, LeaseAsk, LeaseBook, Usage};
pub use node::{NodeFacts, Nodes};
pub use policy::{
    AclSpec, DeviceSpec, GrantEntry, GrantResolved, GrantSpec, GroupSpec, Policy, PolicyChange,
    PolicyEntry, PolicyError, PolicyKind, PolicyObject, PolicySpec, ProjectSpec, RoleSpec, Subject,
    TokenRole, TokenSpec, UserSpec,
};
pub use principal::{Creator, OwnerChain, OwnerLink, Principal, UserVia, WorkloadId};
pub use privilege::{BuiltinRole, GUEST_GRANTABLE, Privilege, PrivilegeSet};
pub use request::{
    BodyDigest, CLOCK_SKEW, COVERED_HEADERS, ChannelPrincipal, KeyDirectory, KeyRecord,
    MAX_PROOF_LIFETIME, NonceUse, ObservedBody, ReplayCache, RequestProof, RequestTarget,
    RequestView, SignerId, VerifyContext, verify_request,
};
pub use scope::{NodeRef, ScopePath};
pub use signed::{Signed, SignedPayload, Verified, VerifyError};
