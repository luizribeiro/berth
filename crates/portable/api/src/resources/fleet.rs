use roost_auth::{FleetSettings, PublicKey, Signed};
use roost_fleet_core::{Assurance, Change, Genesis, Tombstone};
use roost_spec::{code, validate_defaults, validate_limits};
use roost_types::{Blake3, Epoch, FleetId, Name, NodeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, NoBody, NoPath, NoQuery, NoStatus, PutQuery, PutRequest, Resource, RosterQuery,
    declare::ops,
    payload::json_payload,
    validate::{prefixed, validate},
};

pub type FleetSettingsObject = Resource<FleetSettings, NoStatus>;

const BY_THE_NODE: &str =
    "The configuration of roostd does it for a new node, with fleet.admins or fleet.joinTokenFile.";

ops! {
    target: Fleet, runs_on: Local, guests: Never;

    /// Show the fleet this node belongs to
    FLEET_GET: "fleet.get" Get "/v1/fleet"
        (NoPath, NoQuery, NoBody) -> Fleet
        { requires: FleetRead }

    /// Show the defaults and limits of the fleet
    FLEET_SETTINGS_GET: "fleet.settings.get" Get "/v1/fleet/settings"
        (NoPath, NoQuery, NoBody) -> FleetSettingsObject
        { requires: FleetRead }

    /// Replace the defaults and limits of the fleet
    FLEET_SETTINGS_PUT: "fleet.settings.put" Put "/v1/fleet/settings"
        (NoPath, PutQuery, PutRequest<FleetSettings>) -> Applied<FleetSettingsObject>
        {
            requires: FleetModify,
            runs_on: Home,
            uses: [Outside(Handout)],
            shown_by: FLEET_SETTINGS_GET,
            manifest: "fleetSettings",
        }

    /// Show the signed changes of the fleet
    ROSTER_GET: "roster.get" Get "/v1/fleet/roster"
        (NoPath, RosterQuery, NoBody) -> RosterPage
        { requires: FleetRead }

    /// Take in a change or a removal that an authority signed
    ROSTER_APPEND: "roster.append" Post "/v1/fleet/roster"
        (NoPath, NoQuery, AppendChange) -> RosterHead
        { requires: Nothing, caller: Authority, manifest: "signedChanges" }

    /// Give this node's new fleet its first administrator
    FLEET_CLAIM: "fleet.claim" Post "/v1/fleet/claim"
        (NoPath, NoQuery, ClaimFleet) -> Fleet
        { requires: FleetModify, caller: LocalAdmin, not_in_manifest: BY_THE_NODE }

    /// Move this node into the fleet that issued an invite
    FLEET_JOIN: "fleet.join" Post "/v1/fleet/join"
        (NoPath, NoQuery, JoinFleet) -> Fleet
        { requires: NodeModify, target: Node, caller: LocalAdmin, not_in_manifest: BY_THE_NODE }
}

validate! {
    FleetSettings: |settings, issues| {
        let FleetSettings { defaults, limits, project_limits } = settings;
        prefixed(issues, "defaults", validate_defaults(defaults));
        prefixed(issues, "limits", validate_limits(limits));
        for (project, of_project) in project_limits {
            let path = format!("projectLimits.{project}");
            prefixed(issues, &path, validate_limits(of_project));
            if let (Some(all), Some(own)) = (&limits.agent.install, &of_project.agent.install)
                && !own.is_empty()
                && own.is_disjoint(all)
            {
                let message = "the limits of the fleet allow none of this, so the project could \
                               have no VM";
                issues.add(format!("{path}.agent.install"), code::CONFLICT, message);
            }
        }
    }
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

json_payload!(Fleet, RosterHead, RosterPage);
json_payload!(nothing to check: AppendChange, ClaimFleet, JoinFleet);
