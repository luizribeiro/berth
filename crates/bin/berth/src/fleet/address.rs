use std::{fmt, str::FromStr};

use anyhow::Context as _;
use berth_api::{NoBody, NoPath, NoQuery, ops};
use berth_client::node_address;
use berth_fleet_core::NodeAddr;
use berth_types::FleetId;
use data_encoding::BASE64URL_NOPAD;
use serde::{Deserialize, Serialize};

use crate::{app::App, output};

/// Where a fleet is found. Not a secret: whoever has it still needs a key of the fleet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetAddress {
    pub fleet: FleetId,
    pub node: NodeAddr,
}

const PREFIX: &str = "berth-address-";

impl fmt::Display for FleetAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_vec(self).map_err(|_| fmt::Error)?;
        write!(f, "{PREFIX}{}", BASE64URL_NOPAD.encode(&json))
    }
}

/// Reads the text and the JSON that `berth fleet address` prints.
impl FromStr for FleetAddress {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let json = match text.strip_prefix(PREFIX) {
            Some(encoded) => BASE64URL_NOPAD
                .decode(encoded.as_bytes())
                .map_err(|_| "is damaged; copy the whole text".to_owned())?,
            None => text.as_bytes().to_vec(),
        };
        serde_json::from_slice(&json)
            .map_err(|_| "expected what `berth fleet address` prints on a node".to_owned())
    }
}

pub async fn show(app: &App) -> anyhow::Result<()> {
    let client = app.client().await?;
    let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
    let fleet = fleet.await?;
    let roster = client.roster().await?;
    let node = roster
        .node(&fleet.node)
        .context("the roster does not have the node that answers")?;
    let address = FleetAddress {
        fleet: fleet.id,
        node: node_address(&roster, node),
    };
    if app.is_json() {
        return output::json(&address);
    }
    output::line(address)
}

#[cfg(test)]
mod tests {
    use berth_types::NodeId;

    use super::*;

    #[test]
    fn an_address_survives_being_copied() {
        let address = FleetAddress {
            fleet: FleetId::new([1; 16]),
            node: NodeAddr {
                node: NodeId::new([2; 16]),
                transport_key: [3; 32],
                direct: vec!["[2001:db8::1]:7000".parse().unwrap()],
                relays: Vec::new(),
            },
        };
        let text = address.to_string();
        assert!(!text.contains(char::is_whitespace));
        assert_eq!(format!(" {text}\n").parse(), Ok(address.clone()));
        let json = serde_json::to_string_pretty(&address).unwrap();
        assert_eq!(json.parse(), Ok(address));
        for bad in ["", "berth-address-", &text[..text.len() - 6], "attic"] {
            assert!(bad.parse::<FleetAddress>().is_err(), "{bad}");
        }
    }
}
