use roost_auth::SignerId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Applied, KeyPath, NoBody, RevokeQuery, declare::ops, payload::json_payload};

ops! {
    target: Key, runs_on: Home, guests: Never;

    /// Revoke the key of a device or a token for good
    KEY_REVOKE: "key.revoke" Post "/v1/access/keys/{key}/revoke"
        (KeyPath, RevokeQuery, NoBody) -> Applied<RevokedKey>
        { requires: KeyManage, uses: [Outside(Handout)], manifest: "revokedKeys" }
}

/// What `key.revoke` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokedKey {
    pub key: SignerId,
}

json_payload!(RevokedKey);
