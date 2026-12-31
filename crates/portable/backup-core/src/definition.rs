use std::collections::{BTreeMap, BTreeSet};

use roost_auth::lenient;
use roost_caps::Granted;
use roost_spec::{GuestIdentity, VmSpec, write_out};
use roost_types::{DeviceSlot, Labels, Mac, Name, Origins};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// What a VM was when its backup was made, for making another one like it. Only whoever can open the
/// backup reads this, because the user data in it can hold passwords.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackedUpVm {
    pub name: Name,
    pub project: Name,
    pub labels: Labels,
    pub spec: VmSpec,
    /// Which values of the spec nobody chose for this VM.
    pub origins: Origins,
    /// What it had of its backend.
    pub has: Granted,
    pub identity: SavedIdentity,
    /// What a newer version of roost wrote and this one does not know.
    #[serde(skip)]
    pub unknown: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("this version of roost cannot read what the VM was: {0}")]
pub struct DefinitionError(String);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Read {
    name: Name,
    project: Name,
    #[serde(default)]
    labels: Labels,
    spec: Value,
    #[serde(default, deserialize_with = "lenient::entries")]
    origins: Origins,
    #[serde(default)]
    has: Granted,
    identity: SavedIdentity,
}

/// What the guest knows of its hardware, in the form that is stored and sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SavedIdentity {
    #[schemars(with = "String")]
    pub smbios_uuid: Uuid,
    #[schemars(with = "String")]
    pub vmgenid: Uuid,
    pub macs: BTreeMap<DeviceSlot, Mac>,
    pub disk_serials: BTreeMap<DeviceSlot, String>,
    pub ports: BTreeMap<DeviceSlot, u8>,
}

impl From<GuestIdentity> for SavedIdentity {
    fn from(identity: GuestIdentity) -> Self {
        let GuestIdentity {
            smbios_uuid,
            vmgenid,
            macs,
            disk_serials,
            ports,
        } = identity;
        Self {
            smbios_uuid,
            vmgenid,
            macs,
            disk_serials,
            ports,
        }
    }
}

impl From<SavedIdentity> for GuestIdentity {
    fn from(identity: SavedIdentity) -> Self {
        let SavedIdentity {
            smbios_uuid,
            vmgenid,
            macs,
            disk_serials,
            ports,
        } = identity;
        Self {
            smbios_uuid,
            vmgenid,
            macs,
            disk_serials,
            ports,
        }
    }
}

impl BackedUpVm {
    pub fn to_json(&self) -> Result<Vec<u8>, DefinitionError> {
        serde_json::to_vec(self).map_err(|error| DefinitionError(error.to_string()))
    }

    /// What it does not say about the lifetime of the VM means what it did when the backup was made,
    /// and is written out.
    pub fn parse(json: &[u8]) -> Result<Self, DefinitionError> {
        let wrong = |error: serde_json::Error| DefinitionError(error.to_string());
        let mut read: Read = serde_json::from_slice(json).map_err(wrong)?;
        let mut spec = lenient::read::<VmSpec>(read.spec).map_err(wrong)?;
        write_out(&mut spec.value, &mut read.origins);
        Ok(Self {
            name: read.name,
            project: read.project,
            labels: read.labels,
            spec: spec.value,
            origins: read.origins,
            has: read.has,
            identity: read.identity,
            unknown: spec.unknown,
        })
    }
}
