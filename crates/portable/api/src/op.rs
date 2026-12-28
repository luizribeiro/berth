use std::{fmt, marker::PhantomData};

use roost_auth::{GuestExposure, Privilege, TargetKind, guards_manager};
use schemars::{Schema, SchemaGenerator};

use crate::{Payload, PayloadKind, params::PathParams};

roost_types::keyed_enum!(Method {
    Get => "GET",
    Post => "POST",
    Put => "PUT",
    Patch => "PATCH",
    Delete => "DELETE",
});

/// What a caller must prove before authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthKind {
    /// Nothing. Only for facts that are safe to give to anyone.
    Public,
    /// The one-time key of an invite.
    Invite,
    /// A change signed by a fleet authority.
    Authority,
    /// Administrative access on this node's local socket.
    LocalAdmin,
    /// The key of another node of the fleet.
    Node,
    /// Any authenticated principal, which `authorize` then checks.
    Principal,
}

impl AuthKind {
    /// Whether the caller proves who it is before anything else is looked at. The other kinds are
    /// public, or carry their proof in the body.
    pub const fn asks_who(self) -> bool {
        match self {
            Self::Public | Self::Invite | Self::Authority => false,
            Self::LocalAdmin | Self::Node | Self::Principal => true,
        }
    }
}

/// Which node executes the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpScope {
    /// Whichever node the caller asks.
    Local,
    Home,
    /// The node that hosts the target.
    Host,
    /// The node that placement chooses.
    Place,
    /// Every node; the entry node merges the answers.
    Fanout,
}

type SchemaFn = fn(&mut SchemaGenerator) -> Option<Schema>;
type PathSchemaFn = fn(&mut SchemaGenerator) -> Vec<(&'static str, Schema)>;

#[derive(Clone, Copy)]
pub struct OpSpec {
    pub id: &'static str,
    pub method: Method,
    pub path: &'static str,
    pub path_params: &'static [&'static str],
    pub auth: AuthKind,
    /// `None` when any principal may call it, or when the service checks more than the table says.
    pub privilege: Option<Privilege>,
    /// Checked in addition, on the objects that the request names. Which of them apply depends on
    /// the request.
    pub uses: &'static [Privilege],
    pub target: TargetKind,
    /// What to check instead when the request is about another kind of target.
    pub alternate: Option<(TargetKind, Privilege)>,
    pub guest: GuestExposure,
    pub scope: OpScope,
    pub body: PayloadKind,
    pub reply: PayloadKind,
    /// Whether the reply has the object that the operation is about.
    pub shows_object: bool,
    pub success: u16,
    pub summary: &'static str,
    pub path_schemas: PathSchemaFn,
    pub query_schema: SchemaFn,
    pub request_schema: SchemaFn,
    pub response_schema: SchemaFn,
}

impl OpSpec {
    /// By the rule that `authorize` applies. Lists are about no single object, so no manager.
    pub fn guards_manager(&self) -> bool {
        let guards = |privilege| guards_manager(self.id, privilege);
        self.method != Method::Get && self.privilege.is_some_and(guards)
    }

    /// Whether `If-Match` can hold the operation to one version of its object. Everywhere else the
    /// header is an error, because nobody would look at it.
    pub fn takes_version(&self) -> bool {
        match self.method {
            Method::Put | Method::Patch | Method::Delete => {
                !matches!(self.id, "invite.delete" | "self.delete" | "backup.delete")
            }
            Method::Post => matches!(
                self.id,
                "image.import"
                    | "vm.snapshot.create"
                    | "vm.snapshot.restore"
                    | "vm.snapshot.delete"
            ),
            Method::Get => false,
        }
    }

    /// The right that a change takes besides its own because the answer has the whole object. To
    /// change something is not to see it.
    pub fn reads(&self) -> Option<Privilege> {
        if self.method == Method::Get || !self.shows_object {
            return None;
        }
        let mut looks = crate::OPS.iter().filter(|op| op.method == Method::Get);
        looks
            .find(|op| op.shows_object && op.target == self.target)?
            .privilege
    }

    /// `None` when the operation is never about that kind.
    pub fn privilege_for(&self, target: TargetKind) -> Option<Privilege> {
        if target == self.target {
            return self.privilege;
        }
        self.alternate
            .and_then(|(kind, privilege)| (kind == target).then_some(privilege))
    }
}

impl fmt::Debug for OpSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} {})", self.id, self.method, self.path)
    }
}

/// An operation with the types of its path, query, body and reply.
pub struct Op<P, Q, B, R> {
    pub spec: &'static OpSpec,
    _types: PhantomData<fn(P, Q, B) -> R>,
}

impl<P, Q, B, R> Clone for Op<P, Q, B, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P, Q, B, R> Copy for Op<P, Q, B, R> {}

impl<P: PathParams, Q, B: Payload, R: Payload> Op<P, Q, B, R> {
    pub(crate) const fn new(spec: &'static OpSpec) -> Self {
        Self {
            spec,
            _types: PhantomData,
        }
    }

    /// Fills the path template. Parameter types only allow characters that are safe in a path.
    pub fn path(&self, params: &P) -> String {
        params
            .values()
            .into_iter()
            .fold(self.spec.path.to_owned(), |path, (name, value)| {
                path.replace(&format!("{{{name}}}"), &value)
            })
    }
}

pub fn find(id: &str) -> Option<&'static OpSpec> {
    crate::OPS.iter().copied().find(|op| op.id == id)
}
