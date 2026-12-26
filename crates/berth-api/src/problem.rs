use std::fmt;

use berth_auth::{Denied, DenyCode, VerifyError};
use berth_caps::{Need, Rejection, Rejections};
use berth_fleet_core::Decision;
use berth_spec::{FieldError, code};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::payload::json_payload;

macro_rules! problem_codes {
    ($($(#[$doc:meta])* $variant:ident => $key:literal, $status:literal, $title:literal;)*) => {
        berth_types::keyed_enum!(ProblemCode { $($(#[$doc])* $variant => $key,)* } else Unknown);

        impl ProblemCode {
            pub const fn status(self) -> u16 {
                match self { $(Self::$variant => $status,)* }
            }

            pub const fn title(self) -> &'static str {
                match self { $(Self::$variant => $title,)* }
            }
        }
    };
}

problem_codes! {
    Invalid => "invalid", 400, "The request is not valid";
    Unauthenticated => "unauthenticated", 401, "The request is not authenticated";
    /// The request must be signed again.
    ProofStale => "proof_stale", 401, "The request was signed before this node started";
    /// Also for objects that do not exist, when the caller may not know that.
    Forbidden => "forbidden", 403, "Not allowed";
    NotFound => "not_found", 404, "Not found";
    MethodNotAllowed => "method_not_allowed", 405, "Method not allowed";
    AlreadyExists => "already_exists", 409, "Already exists";
    Conflict => "conflict", 409, "Conflicts with the current state";
    /// Two nodes hold a VM with this id or name.
    ClaimedTwice => "claimed_twice", 409, "Two nodes claim the same VM";
    /// The object is not the manager's. It can be adopted.
    ExistsUnmanaged => "exists_unmanaged", 409, "Exists, and was not made by this manager";
    /// A named image is not the content that the request was signed for.
    PinMismatch => "pin_mismatch", 409, "The image changed";
    /// The VM would get other virtual hardware than it was created with.
    AbiChanged => "abi_changed", 409, "The virtual hardware would change";
    ManagedByOther => "managed_by_other", 409, "Managed by something else";
    Locked => "locked", 409, "The object is locked by an operation";
    PreconditionFailed => "precondition_failed", 412, "The object changed in the meantime";
    TooLarge => "too_large", 413, "The request is too large";
    /// The node that can serve the request is in `hint`.
    Misdirected => "misdirected", 421, "Another node must serve this request";
    Unprocessable => "unprocessable", 422, "The object is not valid";
    /// The guest has no such command, user or directory.
    GuestNotFound => "guest_not_found", 422, "The guest does not have this";
    /// The guest's rights or its administrator forbid it.
    GuestNotAllowed => "guest_not_allowed", 422, "The guest does not allow this";
    GuestRefused => "guest_refused", 422, "The guest cannot do this";
    /// Valid, but the backend or the host cannot do it, and will not be able to later.
    Unsupported => "unsupported", 422, "The backend or its host cannot do this";
    RateLimited => "rate_limited", 429, "Too many requests";
    Internal => "internal", 500, "Internal error";
    NotImplemented => "not_implemented", 501, "Not implemented";
    OutcomeUnknown => "outcome_unknown", 502, "The outcome is unknown";
    /// Somebody who could know did not answer, so this is not a `not_found`.
    Unreachable => "unreachable", 503, "A node could not be reached";
    HostUnreachable => "host_unreachable", 503, "The node that runs the VM could not be reached";
    HomeUnreachable => "home_unreachable", 503, "The home node could not be reached";
    NoCapacity => "no_capacity", 503, "No node can take this VM";
    Unavailable => "unavailable", 503, "Temporarily unavailable";
    /// Nobody in the guest answers yet, and berth expects that somebody will soon.
    GuestStarting => "guest_starting", 503, "The guest is still starting";
    /// Nobody in the guest answered, so nothing happened there.
    AgentUnavailable => "agent_unavailable", 503, "The guest cannot be reached";
    Timeout => "timeout", 504, "Timed out";
    /// A code from a newer release.
    Unknown => "unknown", 500, "Unknown error";
}

/// The body of every error reply (RFC 9457).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub r#type: String,
    pub title: String,
    pub status: u16,
    pub code: ProblemCode,
    pub detail: String,
    /// Filled in by the server; matches the audit log.
    #[serde(default)]
    pub request_id: String,
    #[serde(default)]
    pub fields: Vec<FieldError>,
    #[serde(default)]
    pub hint: Option<String>,
}

json_payload!(Problem);

impl Problem {
    pub fn new(code: ProblemCode, detail: impl Into<String>) -> Self {
        Self {
            r#type: format!("urn:berth:problem:{code}"),
            title: code.title().to_owned(),
            status: code.status(),
            code,
            detail: detail.into(),
            request_id: String::new(),
            fields: Vec::new(),
            hint: None,
        }
    }

    pub fn not_implemented(what: &str) -> Self {
        Self::new(
            ProblemCode::NotImplemented,
            format!("{what} is not implemented yet"),
        )
    }

    pub fn unprocessable(fields: Vec<FieldError>) -> Self {
        let detail = fields
            .iter()
            .map(FieldError::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        Self {
            fields,
            ..Self::new(ProblemCode::Unprocessable, detail)
        }
    }

    /// For everything that a backend or its host cannot do. A reason without a path is about the VM
    /// or the host as a whole.
    pub fn unsupported(reasons: Vec<FieldError>) -> Self {
        let detail: Vec<_> = reasons.iter().map(ToString::to_string).collect();
        let fields = reasons.into_iter().filter(|field| !field.path.is_empty());
        Self {
            fields: fields.collect(),
            ..Self::new(ProblemCode::Unsupported, detail.join("; "))
        }
    }

    /// When there is no node for a VM.
    pub fn no_candidate(decision: &Decision) -> Self {
        let nodes: Vec<_> = (decision.rejected.iter())
            .map(|node| format!("{}: {}", node.name, node.reasons.join(", ")))
            .collect();
        let detail = format!("no node can run the VM ({})", nodes.join("; "));
        let unsupported = decision.unsupported();
        if unsupported.is_empty() {
            return Self::new(ProblemCode::NoCapacity, detail);
        }
        // No node lacks anything if the VM is only more than somebody allows, or does not say how much
        // it is.
        let is_mistake =
            |field: &FieldError| matches!(&*field.code, code::OVER_LIMIT | code::REQUIRED);
        let problem = if unsupported.iter().all(is_mistake) {
            Self::unprocessable(unsupported)
        } else {
            Self::unsupported(unsupported)
        };
        Self { detail, ..problem }
    }

    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.title, self.detail)
    }
}

impl std::error::Error for Problem {}

impl From<Rejections> for Problem {
    fn from(rejections: Rejections) -> Self {
        let is_mistake = |rejection: &Rejection| rejection.needs == Need::ConsistentSpec;
        if rejections.0.iter().all(is_mistake) {
            return Self::new(ProblemCode::Internal, rejections.to_string());
        }
        Self::unsupported(rejections.0.into_iter().map(FieldError::from).collect())
    }
}

impl From<Denied> for Problem {
    fn from(denied: Denied) -> Self {
        let code = match denied.code {
            DenyCode::ManagedByOther => ProblemCode::ManagedByOther,
            _ => ProblemCode::Forbidden,
        };
        Self::new(code, denied.detail)
    }
}

impl From<VerifyError> for Problem {
    fn from(error: VerifyError) -> Self {
        let code = match error {
            VerifyError::ProofStale => ProblemCode::ProofStale,
            _ => ProblemCode::Unauthenticated,
        };
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use berth_caps::Cap;
    use berth_fleet_core::RejectedNode;

    use super::*;

    #[test]
    fn a_problem_carries_the_status_of_its_code() {
        for &code in ProblemCode::ALL {
            let problem = Problem::new(code, "detail");
            assert_eq!(problem.status, code.status());
            assert!((400..600).contains(&problem.status), "{code}");
        }
        assert_eq!(Problem::not_implemented("backups").status, 501);
    }

    #[test]
    fn invalid_fields_are_listed_and_summarised() {
        let problem = Problem::unprocessable(vec![FieldError {
            path: "cpu.vcpus".into(),
            code: "out_of_range".into(),
            message: "must be at least 1".into(),
        }]);
        let json = serde_json::to_value(&problem).unwrap();
        assert_eq!(json["code"], "unprocessable");
        assert_eq!(json["type"], "urn:berth:problem:unprocessable");
        assert_eq!(json["fields"][0]["path"], "cpu.vcpus");
        assert_eq!(json["detail"], "cpu.vcpus: must be at least 1");
        assert_eq!(serde_json::from_value::<Problem>(json).unwrap(), problem);
    }

    #[test]
    fn what_a_backend_cannot_do_names_the_fields_that_ask_for_it() {
        let mut rejections = Rejections::default();
        let kvm = Need::HostConfig("KVM".into());
        rejections.push("", kvm, "this host cannot run VMs: no KVM");
        let cap = Need::Cap(Cap::CpuModels);
        rejections.push("cpu.model", cap, "no other CPU; leave out cpu.model");
        let problem = Problem::from(rejections);
        assert_eq!(
            (problem.status, problem.code),
            (422, ProblemCode::Unsupported)
        );
        assert_eq!(
            problem.detail,
            "this host cannot run VMs: no KVM; cpu.model: no other CPU; leave out cpu.model"
        );
        let fields: Vec<_> = problem.fields.iter().map(|field| &field.path).collect();
        assert_eq!(fields, ["cpu.model"]);

        let mut mistake = Rejections::default();
        mistake.push("identity.ports", Need::ConsistentSpec, "two share a port");
        assert_eq!(Problem::from(mistake).code, ProblemCode::Internal);
    }

    #[test]
    fn a_vm_that_is_more_than_anybody_allows_is_a_mistake_of_the_request() {
        let limit = FieldError {
            path: "cpu.vcpus".into(),
            code: code::OVER_LIMIT.into(),
            message: "the limits of the node allow at most 2 for one VM".into(),
        };
        let lack = FieldError::unsupported("cpu.model", "no other CPU");
        let decision = |unsupported: &[&FieldError]| {
            let rejected = unsupported.iter().map(|field| RejectedNode {
                node: berth_types::NodeId::new([1; 16]),
                name: "attic".parse().unwrap(),
                reasons: vec![field.to_string()],
                unsupported: vec![(*field).clone()],
                excluded: false,
            });
            Decision {
                rejected: rejected.collect(),
                ..Decision::default()
            }
        };
        let problem = Problem::no_candidate(&decision(&[&limit]));
        assert_eq!(problem.code, ProblemCode::Unprocessable);
        assert_eq!(
            problem.detail,
            "no node can run the VM (attic: cpu.vcpus: the limits of the node allow at most 2 for one \
             VM)"
        );
        assert_eq!(problem.fields, std::slice::from_ref(&limit));
        let no_size = FieldError {
            path: "disks.root.size".into(),
            code: code::REQUIRED.into(),
            message: "say how large the disk is".into(),
        };
        let problem = Problem::no_candidate(&decision(&[&limit, &no_size]));
        assert_eq!(problem.code, ProblemCode::Unprocessable);
        let problem = Problem::no_candidate(&decision(&[&limit, &lack]));
        assert_eq!(problem.code, ProblemCode::Unsupported);
    }

    #[test]
    fn a_problem_from_a_newer_release_keeps_its_status_and_text() {
        let problem: Problem = serde_json::from_value(serde_json::json!({
            "type": "urn:berth:problem:out_of_ink",
            "title": "Out of ink",
            "status": 507,
            "code": "out_of_ink",
            "detail": "refill it",
            "cartridge": "cyan",
        }))
        .unwrap();
        assert_eq!((problem.code, problem.status), (ProblemCode::Unknown, 507));
        assert_eq!(problem.to_string(), "Out of ink: refill it");
    }

    #[test]
    fn denials_are_403_except_for_foreign_managers() {
        let denied = |code| Denied {
            code,
            detail: "no".into(),
        };
        assert_eq!(Problem::from(denied(DenyCode::NoRole)).status, 403);
        assert_eq!(Problem::from(denied(DenyCode::GuestNever)).status, 403);
        assert_eq!(Problem::from(denied(DenyCode::ManagedByOther)).status, 409);
        assert_eq!(Problem::from(VerifyError::Replayed).status, 401);
        let stale = Problem::from(VerifyError::ProofStale);
        assert_eq!((stale.status, stale.code), (401, ProblemCode::ProofStale));
    }
}
