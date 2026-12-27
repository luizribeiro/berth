//! Who is asking, what they may do, and the only function that decides.

mod authorize;
mod ceilings;
mod demand;
mod handout;
mod json_bytes;
mod key;
mod lease;
pub mod lenient;
#[cfg(test)]
mod newer;
mod node;
mod policy;
mod principal;
mod privilege;
mod replay;
mod request;
mod rights;
mod scope;
mod signed;
mod target;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod vectors;

pub use authorize::{
    AccessRequest, AllowReason, AuthContext, Denied, DenyCode, GuestExposure, Permit,
    SystemAuthority, SystemTask, Use, authorize, authorize_lease, authorize_open, effective,
    effective_of, effective_on, grant_of,
};
pub use ceilings::{Ceilings, NodeCeiling};
pub use demand::{DelegateSpec, Demand};
pub use handout::{check_node_change, check_policy_change};
pub use key::{PublicKey, SignError, Signature, Signer, SoftwareKey};
pub use lease::{LEASE_LIFETIME, Lease, LeaseAsk, LeaseBook, LeaseEntry, Usage};
pub use node::{NodeFacts, Nodes};
pub use policy::{
    AclSpec, Approval, DeviceSpec, EVERYTHING, FleetSettings, GrantEntry, GrantResolved, GrantSpec,
    GroupSpec, Policy, PolicyChange, PolicyEntry, PolicyError, PolicyKind, PolicyObject,
    PolicySpec, ProjectSpec, RoleSpec, Subject, TokenRole, TokenSpec, UserSpec,
};
pub use principal::{Creator, OwnerChain, OwnerLink, Principal, UserVia, WorkloadId};
pub use privilege::{BuiltinRole, GUEST_GRANTABLE, Privilege, PrivilegeSet, guards_manager};
pub use replay::{NonceUse, ReplayCache, ReplayFloor};
pub use request::{
    BodyDigest, CLOCK_SKEW, COVERED_HEADERS, ChannelPrincipal, KeyDirectory, KeyRecord,
    MAX_PROOF_LIFETIME, ObservedBody, RequestProof, RequestTarget, RequestView, SignerId,
    VerifiedRequest, VerifyContext, covered_headers, headers_digest, is_placed, principal_of,
    verify_proof, verify_request,
};
pub use rights::{CONVERGER, manager_meant};
pub use scope::{NodeRef, ScopePath};
pub use signed::{Signed, SignedPayload, Verified, VerifyError};
pub use target::{ObjectRef, Target, TargetKind};
