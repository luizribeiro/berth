use roost_types::{CutBy, Manager, Name, SettingOrigin};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::NodeSummary;
use crate::{NamePath, NoBody, SettingsQuery, declare::ops, payload::json_payload};

ops! {
    target: Project, runs_on: Host, guests: Never;

    /// Show which defaults and limits count for the VMs of a project, and who set them
    SETTINGS_SHOW: "settings.show" Get "/v1/access/projects/{name}/settings"
        (NamePath, SettingsQuery, NoBody) -> SettingsInForce
        {
            requires: ProjectRead,
            uses: [
                Outside(NodeRead on "the node, when the request names one, asked before `project.read`"),
            ],
        }
}

/// What counts for the VMs of a project, from all who have a say in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsInForce {
    pub project: Name,
    /// The node whose own defaults and limits are in this too. They are left out when nobody asked
    /// about a node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeSummary>,
    pub settings: Vec<SettingInForce>,
    /// What only a newer version of the answering node understands. If it can be a limit, this node
    /// makes no VM in the project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<UnknownSetting>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingInForce {
    /// Of the field in the spec of a VM. With `perNode.` in front, it is the most that all VMs of the
    /// project may have together on each node.
    pub path: String,
    /// What a new VM gets if nobody says it for this one. Absent if it gets nothing then. For
    /// `idleTimeoutSeconds`, `keepStoppedSeconds` and `deleteAfterSeconds`, it is what a new ephemeral
    /// VM gets, whether new VMs are ephemeral by default or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<SettingOrigin>,
    /// Whose limit made the default smaller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_by: Option<CutBy>,
    /// Who looks after the object that the value is from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<Manager>,
    /// The most that any VM may have, in the unit of the field. For `disks`, it is the size of all
    /// of them together in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_from: Option<SettingOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnknownSetting {
    /// Whose object has it.
    pub from: SettingOrigin,
    /// In the object.
    pub path: String,
}

json_payload!(SettingsInForce);
