mod access;
mod backup;
mod backup_key;
mod event;
mod fleet;
mod grant;
mod image;
mod invite;
mod meta;
mod node;
mod noderpc;
mod operation;
mod pool;
mod relay;
mod settings;
mod telemetry;
mod vm;
mod volume;
mod workload;

use roost_auth::{OwnerChain, PolicyKind, Signed};
use roost_fleet_core::KeyBinding;
use roost_spec::VmSpec;
use roost_types::{Generation, Labels, Manager, Name, NodeId, ObjectId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error as _},
};
use serde_json::Value;

pub use access::*;
pub use backup::*;
pub use backup_key::*;
pub use event::*;
pub use fleet::*;
pub use grant::*;
pub use image::*;
pub use invite::*;
pub use meta::*;
pub use node::*;
pub use noderpc::*;
pub use operation::*;
pub use pool::*;
pub use relay::*;
pub use settings::*;
pub use telemetry::*;
pub use vm::*;
pub use volume::*;
pub use workload::*;

use crate::{Payload, payload};

// The mistakes in a manifest are listed in the order of these.
crate::declare::families![
    vm, access, settings, relay, invite, backup_key, node, grant, pool, volume, image, event,
    telemetry, operation, backup, noderpc, workload, fleet, meta
];

roost_types::keyed_enum!(Kind {
    Vm => "vm",
    Image => "image",
    Volume => "volume",
    StoragePool => "storagePool",
    Project => "project",
    User => "user",
    Group => "group",
    Role => "role",
    AclEntry => "aclEntry",
    Grant => "grant",
    Token => "token",
    Device => "device",
    Relay => "relay",
    BackupKey => "backupKey",
    Node => "node",
    NodeSettings => "nodeSettings",
    FleetSettings => "fleetSettings",
    Invite => "invite",
    /// A kind from a newer release.
    Unknown => "unknown",
} else Unknown);

impl From<PolicyKind> for Kind {
    fn from(kind: PolicyKind) -> Self {
        match kind {
            PolicyKind::Project => Self::Project,
            PolicyKind::User => Self::User,
            PolicyKind::Group => Self::Group,
            PolicyKind::Role => Self::Role,
            PolicyKind::Acl => Self::AclEntry,
            PolicyKind::Token => Self::Token,
            PolicyKind::Device => Self::Device,
            PolicyKind::Grant => Self::Grant,
            PolicyKind::Settings => Self::FleetSettings,
        }
    }
}

/// The shape of everything the API stores: what was asked for, and what is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "{S}Resource")]
pub struct Resource<S, T> {
    pub kind: Kind,
    pub metadata: Metadata,
    pub spec: S,
    pub status: T,
}

impl<'de, S, T> Deserialize<'de> for Resource<S, T>
where
    S: DeserializeOwned + JsonSchema,
    T: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Sent<T> {
            kind: Kind,
            metadata: Metadata,
            spec: Value,
            status: T,
        }

        let Sent {
            kind,
            mut metadata,
            spec,
            status,
        } = Sent::deserialize(deserializer)?;
        let spec = roost_auth::lenient::read(spec).map_err(D::Error::custom)?;
        metadata.partial |= !spec.unknown.is_empty();
        Ok(Self {
            kind,
            metadata,
            spec: spec.value,
            status,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub id: String,
    pub name: Name,
    pub project: Option<Name>,
    /// Which project of that name. What outlives its project is not in a later one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ObjectId>,
    pub labels: Labels,
    /// Rises when the spec changes.
    pub generation: Generation,
    /// The ETag. Changes with every write.
    pub resource_version: String,
    pub managed_by: Option<Manager>,
    pub created_at: UnixMillis,
    pub owner: Option<OwnerInfo>,
    /// Whether the spec has parts that whoever shows it here is too old to know. They would be lost
    /// if it was written back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

/// The VM whose guest created this object, and the VMs above it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OwnerInfo {
    pub grant: Name,
    /// Root ancestor first, direct parent last.
    pub chain: Vec<VmId>,
}

impl OwnerInfo {
    /// `None` for a VM that no guest created.
    pub fn of(chain: &OwnerChain) -> Option<Self> {
        let (own, ancestors) = chain.links().split_last()?;
        Some(Self {
            grant: own.grant.as_ref()?.name.clone(),
            chain: ancestors.iter().map(|link| link.vm).collect(),
        })
    }
}

/// Creates or replaces an object. Its name and project come from the URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(rename = "Put{S}")]
pub struct PutRequest<S> {
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
}

/// Replaces a VM. It never creates one, because that needs a choice of node.
pub type PutVm = PutRequest<VmSpec>;

/// Creates or replaces a key. The home node may add a key only with somebody's approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(rename = "PutKey{S}")]
pub struct PutKey<S> {
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
    /// Signed by an authority, for the user who has the name now and not for a later one. Not needed
    /// while the home node's own key is an authority.
    #[serde(default)]
    pub binding: Option<Signed<KeyBinding>>,
}

impl<S> From<PutRequest<S>> for PutKey<S> {
    fn from(request: PutRequest<S>) -> Self {
        Self {
            labels: request.labels,
            spec: request.spec,
            binding: None,
        }
    }
}

/// The result of a write, or of a dry run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "Applied{T}")]
pub struct Applied<T> {
    pub changed: bool,
    pub object: T,
}

/// Always says which nodes did not answer, so a short list is never mistaken for a full one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "{T}List")]
pub struct List<T> {
    pub items: Vec<T>,
    #[serde(default)]
    pub unreachable: Vec<UnreachableNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnreachableNode {
    pub id: NodeId,
    pub name: Name,
    pub reason: String,
}

/// For kinds that have no state beyond their spec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoStatus {}

macro_rules! generic_payload {
    ($($type:ident),*) => {
        $(impl<S: JsonSchema> Payload for $type<S> {
            fn schema(generator: &mut schemars::SchemaGenerator) -> Option<schemars::Schema> {
                payload::json_schema::<Self>(generator)
            }
        })*
    };
}

generic_payload!(List, PutKey, PutRequest);

impl<T: JsonSchema + Payload> Payload for Applied<T> {
    const HAS_OBJECT: bool = T::HAS_OBJECT;

    fn schema(generator: &mut schemars::SchemaGenerator) -> Option<schemars::Schema> {
        payload::json_schema::<Self>(generator)
    }
}

impl<S: JsonSchema, T: JsonSchema> Payload for Resource<S, T> {
    const HAS_OBJECT: bool = true;

    fn schema(generator: &mut schemars::SchemaGenerator) -> Option<schemars::Schema> {
        payload::json_schema::<Self>(generator)
    }
}
