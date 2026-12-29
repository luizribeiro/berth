use std::{collections::BTreeSet, net::SocketAddr};

use roost_auth::Signed;
use roost_fleet_core::{InviteAccept, InviteGrant};
use roost_types::{InviteId, Labels, Name, UnixMillis};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    InvitePath, List, NoBody, NoPath, NoQuery, RosterPage, declare::ops, lenient::open_enum,
    payload::json_payload,
};

const SECRET: &str = "An invite is a secret, and a manifest is not.";

// Whoever may manage a user's keys may also invite a device of that user.
ops! {
    target: Fleet, runs_on: Home, guests: Never;

    /// List invites
    INVITE_LIST: "invite.list" Get "/v1/fleet/invites"
        (NoPath, NoQuery, NoBody) -> List<Invite>
        { requires: FleetModify, or: (KeyManage on Key) }

    /// Announce an invite signed by an authority
    INVITE_CREATE: "invite.create" Post "/v1/fleet/invites"
        (NoPath, NoQuery, CreateInvite) -> Invite
        {
            requires: FleetModify,
            or: (KeyManage on Key),
            success: 201,
            not_in_manifest: SECRET,
        }

    /// Revoke an invite
    INVITE_DELETE: "invite.delete" Delete "/v1/fleet/invites/{invite}"
        (InvitePath, NoQuery, NoBody) -> NoBody
        {
            requires: FleetModify,
            or: (KeyManage on Key),
            success: 204,
            version: Never,
            not_in_manifest: SECRET,
        }

    /// Join the fleet with an invite
    INVITE_ACCEPT: "invite.accept" Post "/v1/fleet/accept"
        (NoPath, NoQuery, AcceptInvite) -> RosterPage
        { requires: Nothing, caller: Invite, not_in_manifest: SECRET }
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

roost_types::keyed_enum!(InviteState {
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

json_payload!(Invite);
json_payload!(nothing to check: AcceptInvite, CreateInvite);
