use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

use berth_auth::PublicKey;
use berth_types::{Arch, Labels, Name, NodeId, UnixMillis};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeRecord {
    pub id: NodeId,
    pub name: Name,
    pub sign_key: PublicKey,
    /// The ed25519 key of the node's transport endpoint.
    pub transport_key: [u8; 32],
    pub arch: Arch,
    pub labels: Labels,
    pub pools: BTreeSet<Name>,
    /// Never chosen unless a spec names the node.
    pub explicit_only: bool,
    /// Hints only: the transport key decides who answers.
    pub addrs: Vec<SocketAddr>,
    pub joined: UnixMillis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelayRecord {
    pub name: Name,
    pub url: String,
    /// Addresses for the URL's host, so no public DNS is needed.
    pub host_hints: Vec<IpAddr>,
    /// The node that runs the relay, if it is one of ours.
    pub node: Option<NodeId>,
    pub disabled: bool,
}

/// How to reach a node, and the key it must prove.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeAddr {
    pub node: NodeId,
    pub transport_key: [u8; 32],
    pub direct: Vec<SocketAddr>,
    pub relays: Vec<RelayRecord>,
}
