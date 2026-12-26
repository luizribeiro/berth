use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

use berth_auth::{FleetSettings, PublicKey, Signed};
use berth_fleet_core::{Assurance, Change, Genesis, InviteAccept, InviteGrant, Tombstone};
use berth_types::{Blake3, Epoch, FleetId, InviteId, Labels, Name, NodeId, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoStatus, Resource, lenient::open_enum, payload::json_payload};

pub type Relay = Resource<RelaySpec, NoStatus>;
pub type FleetSettingsObject = Resource<FleetSettings, NoStatus>;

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

/// Announces an invite that the caller signed. The one-time secret never reaches the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateInvite {
    pub invite: Signed<InviteGrant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Invite {
    pub id: InviteId,
    pub kind: InviteSummary,
    pub not_after: UnixMillis,
    pub state: InviteState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    remote = "Self"
)]
pub enum InviteSummary {
    Node {
        labels: Labels,
        pools: BTreeSet<Name>,
        explicit_only: bool,
    },
    Device {
        user: Name,
        roles_ceiling: Option<Name>,
    },
    Unknown,
}

open_enum!(InviteSummary);

berth_types::keyed_enum!(InviteState {
    Open => "open",
    Used => "used",
    Revoked => "revoked",
    Expired => "expired",
    /// The user or the role that it names was deleted.
    Void => "void",
    Unknown => "unknown",
} else Unknown);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcceptInvite {
    pub invite: Signed<InviteGrant>,
    pub accept: Signed<InviteAccept>,
    /// Where a node listens. Not signed, because the transport key decides who answers there.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub addrs: Vec<SocketAddr>,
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
    RosterSync,
);
