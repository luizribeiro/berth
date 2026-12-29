use roost_auth::{Principal, PrivilegeSet, ScopePath};
use roost_types::NodeId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{EffectiveQuery, NoBody, NoPath, NoQuery, declare::ops, payload::json_payload};

ops! {
    target: Access, runs_on: Local, guests: Never;

    /// Show who the caller is
    WHOAMI_GET: "whoami.get" Get "/v1/whoami"
        (NoPath, NoQuery, NoBody) -> WhoAmI
        { requires: Nothing, target: System, guests: SelfOnly }

    /// Show what a user or token may do at a path
    ACCESS_EFFECTIVE: "access.effective" Get "/v1/access/effective"
        (NoPath, EffectiveQuery, NoBody) -> EffectiveAccess
        {
            requires: Nothing,
            uses: [
                Outside(AccessRead on "the policy, when the request names a user or a token, even if that is the caller"),
            ],
        }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WhoAmI {
    pub principal: Principal,
    pub node: NodeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveAccess {
    pub path: ScopePath,
    #[serde(deserialize_with = "roost_auth::lenient::items")]
    pub privileges: PrivilegeSet,
}

json_payload!(EffectiveAccess, WhoAmI);
