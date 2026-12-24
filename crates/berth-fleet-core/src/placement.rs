use std::collections::BTreeSet;

use berth_auth::SignedPayload;
use berth_caps::CapSet;
use berth_spec::{ImageRef, PlacementSpec, VmSpec};
use berth_types::{Arch, GiB, ImageFormat, MiB, Millis, Name, NodeId, Sha256, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Roster;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Capacity {
    pub vcpus: u32,
    pub memory: MiB,
    pub disk: GiB,
}

/// What a node says about itself. Pool, labels and explicit-only come from the roster instead, so a
/// node cannot attract VMs by claiming them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeAdvert {
    pub schema: u16,
    /// Rises with every advert of the node, so an old one cannot replace a newer one.
    pub seq: u64,
    pub node: NodeId,
    pub at: UnixMillis,
    pub arch: Arch,
    pub capacity: Capacity,
    pub free: Capacity,
    pub caps: CapSet,
    /// Always `none` until capabilities are proven by tests on the node.
    pub evidence: String,
    pub images: BTreeSet<Sha256>,
    pub storage: Vec<StorageAdvert>,
    pub version: String,
}

impl SignedPayload for NodeAdvert {
    const DOMAIN: &'static str = "berth/advert/v1";
    const MAX_LEN: usize = 256 << 10;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageAdvert {
    pub name: Name,
    pub free: GiB,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageFacts {
    pub digest: Sha256,
    pub format: ImageFormat,
    pub arch: Option<Arch>,
    /// In bytes.
    pub size: u64,
    /// In bytes.
    pub virtual_size: u64,
}

/// What a node must have to run a spec, derived the same way everywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Requirements {
    pub arch: Option<Arch>,
    pub capacity: Capacity,
    pub caps: CapSet,
    pub images: BTreeSet<ImageRef>,
    /// Disk needed in each storage pool.
    pub storage: Vec<StorageAdvert>,
}

pub fn requirements(_spec: &VmSpec, _image: Option<&ImageFacts>) -> Requirements {
    todo!()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub node: NodeId,
    /// The advert, or why there is none.
    pub offer: Result<NodeAdvert, String>,
    pub rtt: Option<Millis>,
    /// Refusals and boot failures of this node in the last hour.
    pub recent_failures: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Decision {
    /// Best first.
    pub chosen: Vec<ScoredNode>,
    pub rejected: Vec<RejectedNode>,
}

/// Every term is 0 to 1000 and higher is better, so the choice can be explained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScoredNode {
    pub node: NodeId,
    pub name: Name,
    pub total: u32,
    /// Weight 40: the smallest free fraction left after placement, or its inverse to pack.
    pub headroom: u32,
    /// Weight 30: the node already has the image.
    pub cached: u32,
    /// Weight 20: close to the requester, or to the VM named by `near`.
    pub near: u32,
    /// Weight 10: few recent failures.
    pub history: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RejectedNode {
    pub node: NodeId,
    pub name: Name,
    pub reasons: Vec<String>,
}

/// Filters, then scores. Deterministic, so every node reaches the same decision.
pub fn decide(
    _requirements: &Requirements,
    _placement: &PlacementSpec,
    _candidates: &[Candidate],
    _roster: &Roster,
) -> Decision {
    todo!()
}
