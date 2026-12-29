use std::collections::{BTreeMap, BTreeSet};

use roost_types::{NodeId, StorageCapability};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, DeleteQuery, List, ListQuery, NoBody, NoPath, PoolPath, ProjectQuery, PutQuery,
    PutRequest, Resource,
    declare::ops,
    rule::object_family,
    validate::{absolute, validate},
};

pub type StoragePool = Resource<StoragePoolSpec, StoragePoolStatus>;

ops! {
    collection: StoragePool(StoragePoolSpec, PoolPath, ProjectQuery, PutRequest) in storage_pools
        [STORAGE_LIST, STORAGE_GET, STORAGE_PUT, STORAGE_DELETE],
    target: Storage, runs_on: Local, guests: Never;

    /// List storage pools
    STORAGE_LIST: "storage.list" Get "/v1/storage-pools"
        (NoPath, ListQuery, NoBody) -> List<StoragePool>
        { requires: StorageRead }

    /// Show a storage pool
    STORAGE_GET: "storage.get" Get "/v1/storage-pools/{pool}"
        (PoolPath, ProjectQuery, NoBody) -> StoragePool
        { requires: StorageRead }

    /// Create or replace a storage pool
    STORAGE_PUT: "storage.put" Put "/v1/storage-pools/{pool}"
        (PoolPath, PutQuery, PutRequest<StoragePoolSpec>) -> Applied<StoragePool>
        { requires: StorageModify, shown_by: STORAGE_GET, manifest: "storagePools" }

    /// Delete a storage pool
    STORAGE_DELETE: "storage.delete" Delete "/v1/storage-pools/{pool}"
        (PoolPath, DeleteQuery, NoBody) -> NoBody
        { requires: StorageModify, success: 204, manifest: "storagePools" }
}

validate! {
    StoragePoolSpec: |pool, issues| {
        if let Some(path) = &pool.path {
            absolute(issues, "path", path);
        }
    }
}

object_family! {
    /// What an image or a volume is made from, and where it goes.
    StoredObject {
        /// the image that is converted
        One Source: [ImageRead, ImageUse],
        /// the storage pool that is written
        One Pool: [StorageUse],
    }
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
