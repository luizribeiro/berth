use roost_spec::code;
use roost_types::{GiB, Name, NodeId, VmId, VolumeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, DeleteQuery, List, ListQuery, NoBody, NoPath, ProjectQuery, PutQuery, PutRequest,
    Resource, StoredObject, VolumePath, declare::ops, validate::validate,
};

pub type Volume = Resource<VolumeSpec, VolumeStatus>;

ops! {
    collection: Volume(VolumeSpec, VolumePath, ProjectQuery, PutRequest) in volumes
        [VOLUME_LIST, VOLUME_GET, VOLUME_PUT, VOLUME_DELETE],
    target: Volume, runs_on: Local, guests: Never;

    /// List volumes
    VOLUME_LIST: "volume.list" Get "/v1/volumes"
        (NoPath, ListQuery, NoBody) -> List<Volume>
        { requires: VolumeRead }

    /// Show a volume
    VOLUME_GET: "volume.get" Get "/v1/volumes/{volume}"
        (VolumePath, ProjectQuery, NoBody) -> Volume
        { requires: VolumeRead }

    /// Create or replace a volume
    VOLUME_PUT: "volume.put" Put "/v1/volumes/{volume}"
        (VolumePath, PutQuery, PutRequest<VolumeSpec>) -> Applied<Volume>
        {
            requires: VolumeCreate,
            uses: [One(StoredObject::Pool, StorageUse)],
            shown_by: VOLUME_GET,
            manifest: "volumes",
        }

    /// Delete a volume
    VOLUME_DELETE: "volume.delete" Delete "/v1/volumes/{volume}"
        (VolumePath, DeleteQuery, NoBody) -> NoBody
        { requires: VolumeDelete, success: 204, manifest: "volumes" }
}

const MAX_VOLUME: GiB = GiB(64 << 10);

validate! {
    VolumeSpec: |volume, issues| {
        if !(GiB(1)..=MAX_VOLUME).contains(&volume.size) {
            issues.add("size", code::OUT_OF_RANGE, format!("must be 1 to {}", MAX_VOLUME.0));
        }
    }
}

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
