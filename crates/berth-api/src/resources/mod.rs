mod access;
mod fleet;
mod node;
mod operation;
mod storage;
mod vm;
mod workload;

use berth_spec::VmSpec;
use berth_types::{Generation, Labels, Name, NodeId, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use access::*;
pub use fleet::*;
pub use node::*;
pub use operation::*;
pub use storage::*;
pub use vm::*;
pub use workload::*;

use crate::{Payload, payload};

berth_types::keyed_enum!(Kind {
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
    Node => "node",
    NodeSettings => "nodeSettings",
    Invite => "invite",
});

/// The shape of everything the API stores: what was asked for, and what is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resource<S, T> {
    pub kind: Kind,
    pub metadata: Metadata,
    pub spec: S,
    pub status: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Metadata {
    pub id: String,
    pub name: Name,
    pub project: Option<Name>,
    pub labels: Labels,
    /// Rises when the spec changes.
    pub generation: Generation,
    /// The ETag. Changes with every write.
    pub resource_version: String,
    pub managed_by: Option<Name>,
    pub created_at: UnixMillis,
    pub owner: Option<OwnerInfo>,
}

/// The VM whose guest created this object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerInfo {
    pub grant: Name,
    /// Root ancestor first, direct parent last.
    pub chain: Vec<VmId>,
}

/// Creates or replaces an object. Its name and project come from the URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutRequest<S> {
    #[serde(default)]
    pub labels: Labels,
    pub spec: S,
}

pub type PutVm = PutRequest<VmSpec>;

/// The result of a write, or of a dry run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Applied<T> {
    pub changed: bool,
    pub object: T,
}

/// Always says which nodes did not answer, so a short list is never mistaken for a full one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct List<T> {
    pub items: Vec<T>,
    #[serde(default)]
    pub unreachable: Vec<UnreachableNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UnreachableNode {
    pub id: NodeId,
    pub name: Name,
    pub reason: String,
}

/// For kinds that have no state beyond their spec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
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

generic_payload!(Applied, List, PutRequest);

impl<S: JsonSchema, T: JsonSchema> Payload for Resource<S, T> {
    fn schema(generator: &mut schemars::SchemaGenerator) -> Option<schemars::Schema> {
        payload::json_schema::<Self>(generator)
    }
}
