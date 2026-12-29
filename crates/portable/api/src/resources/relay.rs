use std::net::IpAddr;

use roost_types::Name;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    NoStatus, Resource,
    declare::collection,
    validate::{RELAY, url, validate},
};

pub type Relay = Resource<RelaySpec, NoStatus>;

collection! {
    Relay(RelaySpec, PutRequest),
    id: "relay", path: "/v1/fleet/relays", manifest: relays as "relays",
    target: Relay, guests: Never,
    read: (RelayRead, Local), write: (RelayModify, Home),
    RELAY_LIST: "List relays",
    RELAY_GET: "Show a relay",
    RELAY_PUT: "Create or replace a relay",
    RELAY_DELETE: "Delete a relay",
}

validate! {
    RelaySpec: |relay, issues| { url(issues, "url", &relay.url, RELAY); }
}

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
