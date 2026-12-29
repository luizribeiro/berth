use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{NoBody, NoPath, NoQuery, declare::ops, payload::json_payload};

ops! {
    target: System, runs_on: Local, guests: Never, caller: Public;

    /// Show the Roost version and API version
    VERSION_GET: "version.get" Get "/v1/version"
        (NoPath, NoQuery, NoBody) -> Version
        { requires: Nothing, guests: SelfOnly }

    /// Show the OpenAPI document
    OPENAPI_GET: "openapi.get" Get "/v1/openapi.json"
        (NoPath, NoQuery, NoBody) -> Value
        { requires: Nothing }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub version: String,
    pub api: String,
}

json_payload!(Version);
