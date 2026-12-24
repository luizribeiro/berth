use std::net::IpAddr;

use berth_auth::{PublicKey, Signed};
use berth_fleet_core::{Change, Genesis, InviteAccept, InviteGrant};
use berth_types::{Blake3, FleetId, InviteId, Labels, Name, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, payload::json_payload};

pub type Relay = Resource<RelaySpec, NoStatus>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelaySpec {
    pub url: String,
    /// Addresses for the URL's host, for clients that cannot or should not resolve it.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub host_hints: Vec<IpAddr>,
    /// The node that runs the relay, if it is one of the fleet's.
    #[serde(default)]
    pub node: Option<Name>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Fleet {
    pub id: FleetId,
    pub node: NodeId,
    pub home: NodeId,
    /// False while the only authority is the node itself.
    pub claimed: bool,
    pub authorities: Vec<AuthorityInfo>,
    pub seq: u64,
    pub head: Blake3,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthorityInfo {
    pub name: Name,
    pub key: PublicKey,
}

/// Every change after the requested one, in order. The receiver verifies them all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RosterPage {
    pub genesis: Signed<Genesis>,
    pub changes: Vec<Signed<Change>>,
    pub seq: u64,
    pub head: Blake3,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppendChange {
    pub change: Signed<Change>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RosterHead {
    pub seq: u64,
    pub head: Blake3,
}

/// Makes a device key the fleet's authority in place of the node's own key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaimFleet {
    pub user: Name,
    pub device: Name,
    pub public_key: PublicKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JoinFleet {
    /// An invite token for a node.
    pub invite: String,
    #[serde(default)]
    pub name: Option<Name>,
}

/// Announces an invite that the caller signed. The one-time secret never reaches the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateInvite {
    pub invite: Signed<InviteGrant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Invite {
    pub id: InviteId,
    pub kind: InviteSummary,
    pub not_after: UnixMillis,
    pub state: InviteState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum InviteSummary {
    Node {
        labels: Labels,
        pool: Option<Name>,
        explicit_only: bool,
    },
    Device {
        user: Name,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InviteState {
    Open,
    Used,
    Revoked,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcceptInvite {
    pub invite: Signed<InviteGrant>,
    pub accept: Signed<InviteAccept>,
}

json_payload!(
    AcceptInvite,
    AppendChange,
    ClaimFleet,
    CreateInvite,
    Fleet,
    Invite,
    JoinFleet,
    RosterHead,
    RosterPage,
);
