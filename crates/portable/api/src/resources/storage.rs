use std::collections::{BTreeMap, BTreeSet};

use roost_types::{
    Arch, GiB, ImageFormat, Name, NodeId, Sha256, StorageCapability, UnixMillis, VmId, VolumeId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Resource, lenient::open_enum};

pub type Image = Resource<ImageSpec, ImageStatus>;
pub type Volume = Resource<VolumeSpec, VolumeStatus>;
pub type StoragePool = Resource<StoragePoolSpec, StoragePoolStatus>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConvertImage {
    /// A local image that the caller can read and use.
    pub source: Name,
    /// Expected digest of the original bytes.
    pub sha256: Sha256,
    /// Format of the new image.
    pub format: ImageFormat,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

crate::payload::json_payload!(ConvertImage);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageSpec {
    /// Where to download the image. Absent for an image that was uploaded.
    #[serde(default)]
    pub url: Option<String>,
    pub sha256: Sha256,
    /// Never guessed from the content.
    pub format: ImageFormat,
    #[serde(default)]
    pub arch: Option<Arch>,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ImageStatus {
    pub state: ImageState,
    pub node: NodeId,
    /// In bytes.
    pub size: u64,
    /// In bytes.
    pub virtual_size: u64,
    pub imported_at: Option<UnixMillis>,
    pub used_by: Vec<VmId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    remote = "Self"
)]
pub enum ImageState {
    Pending,
    Downloading { received: u64 },
    Verifying,
    Ready,
    Failed { reason: String },
    Unknown,
}

open_enum!(ImageState);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VolumeSpec {
    /// In GiB. It can only grow, also while a VM uses the volume.
    pub size: GiB,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VolumeStatus {
    pub id: VolumeId,
    pub node: NodeId,
    pub attached_to: Option<VmId>,
    /// In bytes.
    pub allocated: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct StoragePoolSpec {
    /// A directory under one of the node's storage roots. Absent for the node's own state directory.
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StoragePoolStatus {
    pub node: NodeId,
    /// Pool operations known to be supported. Older nodes omit this field.
    #[serde(
        default,
        deserialize_with = "roost_caps::known",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub capabilities: BTreeSet<StorageCapability>,
    /// Reasons unavailable pool operations are disabled, by capability key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lacking: BTreeMap<String, String>,
    /// In bytes.
    pub total: u64,
    /// In bytes.
    pub used: u64,
    /// In bytes.
    pub free: u64,
    /// Why nobody can use the pool now, for example because its disk is not mounted. Nobody knows
    /// then what is in it, and the numbers are 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}
