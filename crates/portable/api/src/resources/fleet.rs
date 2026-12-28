use roost_auth::{FleetSettings, PublicKey, Signed};
use roost_fleet_core::{Assurance, Change, Genesis, Tombstone};
use roost_types::{Blake3, Epoch, FleetId, Name, NodeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, payload::json_payload};

pub type FleetSettingsObject = Resource<FleetSettings, NoStatus>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Fleet {
    pub id: FleetId,
    pub node: NodeId,
    pub home: NodeId,
    /// False while the only authority is the node itself.
    pub claimed: bool,
    pub authorities: Vec<AuthorityInfo>,
    /// Rises when an authority moves the home.
    pub epoch: Epoch,
    pub seq: u64,
    pub head: Blake3,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthorityInfo {
    pub name: Name,
    pub key: PublicKey,
    pub assurance: Assurance,
}

/// Every change after the requested one, in order. The receiver verifies them all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RosterPage {
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    /// All of them, because they have no place in the order.
    pub tombstones: Vec<Signed<Tombstone>>,
    pub epoch: Epoch,
    pub seq: u64,
    pub head: Blake3,
}

/// What a node knows, for another node that answers with what it knows itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RosterSync {
    /// The newest state of the asking node.
    pub head: RosterHead,
    /// Up to `head`, from the last change that both are known to have. Empty if that is unknown.
    #[serde(default)]
    pub changes: Vec<Signed<Change>>,
    #[serde(default)]
    pub tombstones: Vec<Signed<Tombstone>>,
}

/// Something an authority signed, for the fleet to take in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AppendChange {
    Change(Signed<Change>),
    /// Takes effect at any node, without the home node.
    Tombstone(Signed<Tombstone>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RosterHead {
    pub epoch: Epoch,
    pub seq: u64,
    pub head: Blake3,
}

/// Makes a user the first administrator, with an authority in place of the node's own key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaimFleet {
    pub user: Name,
    /// Signs changes of the roster. Rarely used, so it can live in hardware.
    pub authority: NewKey,
    /// Signs the user's everyday requests.
    pub device: NewKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewKey {
    pub name: Name,
    pub public_key: PublicKey,
    pub assurance: Assurance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JoinFleet {
    /// An invite token for a node.
    pub invite: String,
    #[serde(default)]
    pub name: Option<Name>,
}

json_payload!(
    AppendChange,
    ClaimFleet,
    Fleet,
    JoinFleet,
    RosterHead,
    RosterPage,
    RosterSync,
);
