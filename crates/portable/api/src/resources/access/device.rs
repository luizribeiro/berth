use roost_auth::DeviceSpec;
use roost_types::DeviceId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Resource, Validate, declare::collection};

pub type Device = Resource<DeviceSpec, DeviceStatus>;

collection! {
    Device(DeviceSpec, PutKey),
    id: "device", path: "/v1/access/devices", manifest: devices as "devices",
    target: Key, guests: Never,
    enrolled: true,
    read: (KeyRead, Local),
    write: (KeyManage, Home, uses: [Outside(Handout)]),
    DEVICE_LIST: "List devices",
    DEVICE_GET: "Show a device",
    DEVICE_PUT: "Create or replace a device",
    DEVICE_DELETE: "Revoke a device for good and free its name",
}

impl Validate for DeviceSpec {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub id: DeviceId,
    /// For good. The name can be given to another key.
    pub revoked: bool,
}
