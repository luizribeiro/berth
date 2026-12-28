use roost_auth::{AllowReason, DenyCode, Principal};
use roost_types::{Blake3, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AuditQuery, List, NoBody, NoPath, declare::ops, lenient::open_enum};

ops! {
    target: Audit, runs_on: Fanout, guests: Never;

    /// List authorization decisions
    AUDIT_LIST: "audit.list" Get "/v1/audit"
        (NoPath, AuditQuery, NoBody) -> List<AuditRecord>
        { requires: AuditRead }
}

/// One decision, whatever it was. Equal denials in quick succession share a record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord {
    pub at: UnixMillis,
    pub node: NodeId,
    pub request_id: String,
    /// Absent when nobody was authenticated.
    pub principal: Option<Principal>,
    pub op: String,
    pub target: String,
    pub verdict: Verdict,
    pub peer: PeerKind,
    /// Digest of the signed request, if there was one.
    pub proof: Option<Blake3>,
    /// How many times the same happened within a short time. `at` is the time of the last one.
    #[serde(default = "one")]
    pub count: u32,
}

fn one() -> u32 {
    1
}

impl AuditRecord {
    pub fn is_allowed(&self) -> bool {
        matches!(self.verdict, Verdict::Allow { .. })
    }

    /// Also when the guest's node passed the request on.
    pub fn is_from_guest(&self) -> bool {
        self.peer == PeerKind::Guest || matches!(self.principal, Some(Principal::Workload(_)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    remote = "Self"
)]
pub enum Verdict {
    Allow {
        reason: AllowReason,
    },
    Deny {
        code: DenyCode,
    },
    Unauthenticated {
        reason: String,
    },
    /// Turned away before it became a request: by a VM's proxy, a relay or the transport.
    Refused {
        reason: String,
    },
    Unknown,
}

open_enum!(Verdict);

roost_types::keyed_enum!(PeerKind {
    LocalSocket => "localSocket",
    Fleet => "fleet",
    Guest => "guest",
    /// Somebody at a relay of this node.
    Relay => "relay",
    /// roostd itself.
    System => "system",
    Unknown => "unknown",
} else Unknown);
