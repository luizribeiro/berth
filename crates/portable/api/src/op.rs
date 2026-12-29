use std::{fmt, marker::PhantomData};

use roost_auth::{GuestExposure, Privilege, TargetKind, guards_manager};
use schemars::{JsonSchema, Schema, SchemaGenerator};

use crate::{InManifest, Payload, PayloadKind, Rule, params::PathParams, payload::json_schema};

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

/// Whether `If-Match` can hold an operation to one version of its object. Where it cannot, the header
/// is an error, because nobody would look at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfMatch {
    Never,
    Optional,
    /// Asked for only after the permit, so that a refusal says nothing about the object.
    Required(&'static str),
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
    /// `None` when whoever is let in by [`Self::auth`] needs no right for the operation itself. Its rules
    /// can still ask for one.
    pub privilege: Option<Privilege>,
    /// Checked in addition, in this order.
    pub rules: &'static [Rule],
    pub target: TargetKind,
    /// What to check instead when the request is about another kind of target.
    pub alternate: Option<(TargetKind, Privilege)>,
    pub guest: GuestExposure,
    pub scope: OpScope,
    pub version: IfMatch,
    pub body: PayloadKind,
    pub reply: PayloadKind,
    /// Whether the reply has the object that the operation is about.
    pub shows_object: bool,
    /// The operation that shows this object to whoever only wants to look at it.
    pub shown_by: Option<&'static OpSpec>,
    pub manifest: InManifest,
    pub success: u16,
    pub summary: &'static str,
    pub path_schemas: PathSchemaFn,
    pub query_schema: SchemaFn,
    pub request_schema: SchemaFn,
    pub response_schema: SchemaFn,
}

impl OpSpec {
    /// What the types say, and what is so unless a declaration says something else.
    pub(crate) const fn of<P: PathParams, Q: JsonSchema, B: Payload, R: Payload>(
        method: Method,
    ) -> Self {
        Self {
            id: "",
            method,
            path: "",
            path_params: P::NAMES,
            auth: AuthKind::Principal,
            privilege: None,
            rules: &[],
            target: TargetKind::System,
            alternate: None,
            guest: GuestExposure::Never,
            scope: OpScope::Local,
            version: match method {
                Method::Put | Method::Patch | Method::Delete => IfMatch::Optional,
                Method::Get | Method::Post => IfMatch::Never,
            },
            body: B::KIND,
            reply: R::KIND,
            shows_object: R::HAS_OBJECT,
            shown_by: None,
            manifest: InManifest::Unrelated,
            success: 200,
            summary: "",
            path_schemas: P::schemas,
            query_schema: json_schema::<Q>,
            request_schema: B::schema,
            response_schema: R::schema,
        }
    }

    /// Every privilege that a request can need besides [`Self::privilege`] and [`Self::reads`], without
    /// those that depend on what it gives to others.
    pub fn uses(&self) -> Vec<Privilege> {
        distinct(self.rules.iter().copied())
    }

    /// All that a request is asked for besides [`Self::privilege`], in the order of the checks: the
    /// rules that the permit is about, then [`Self::reads`], and then what is [`Rule::Outside`] of the
    /// permit.
    pub fn checks(&self) -> impl Iterator<Item = Rule> + '_ {
        let rules = self.rules.iter().copied();
        rules
            .clone()
            .filter(|rule| !matches!(rule, Rule::Outside(_)))
            .chain(self.reads().map(Rule::OnTarget))
            .chain(rules.filter(|rule| matches!(rule, Rule::Outside(_))))
    }

    /// The privileges of [`Self::checks`], each at the first check that asks for it.
    pub fn asks_for(&self) -> Vec<Privilege> {
        distinct(self.checks())
    }

    /// By the rule that `authorize` applies. Lists are about no single object, so no manager.
    pub fn guards_manager(&self) -> bool {
        let guards = |privilege| guards_manager(self.id, privilege);
        self.method != Method::Get && self.privilege.is_some_and(guards)
    }

    pub fn takes_version(&self) -> bool {
        self.version != IfMatch::Never
    }

    pub fn requires_version(&self) -> bool {
        matches!(self.version, IfMatch::Required(_))
    }

    /// The right that a change takes besides its own because the answer has the whole object. To
    /// change something is not to see it.
    pub fn reads(&self) -> Option<Privilege> {
        self.shown_by?.privilege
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

/// What the rules name, without repetitions.
fn distinct(rules: impl Iterator<Item = Rule>) -> Vec<Privilege> {
    let mut distinct = Vec::new();
    for privilege in rules.flat_map(|rule| rule.privileges()) {
        if !distinct.contains(&privilege) {
            distinct.push(privilege);
        }
    }
    distinct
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
