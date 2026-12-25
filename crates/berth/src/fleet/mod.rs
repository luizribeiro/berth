//! Members of the fleet, and the keys that decide about them.

mod init;

use berth_api::{Fleet, NoBody, NoPath, NoQuery, ops};
use berth_fleet_core::Roster;

use crate::{app::App, keys, output};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Become the first administrator of a new node.
    Init(init::Init),
    /// Show the fleet, and the keys that it trusts.
    Status,
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Init(options) => init::init(app, options).await,
        Command::Status => status(app).await,
    }
}

async fn status(app: &App) -> anyhow::Result<()> {
    let client = app.client().await?;
    let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
    let fleet = fleet.await?;
    if let Some(context) = client.context() {
        app.refresh(&client, &context.name).await?;
    }
    print(app, &fleet)
}

fn print(app: &App, fleet: &Fleet) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(fleet);
    }
    let home = if fleet.home == fleet.node {
        format!("{} (this node)", fleet.home)
    } else {
        fleet.home.to_string()
    };
    let mut lines = vec![
        ("fleet", fleet.id.to_string()),
        ("node", fleet.node.to_string()),
        ("home", home),
        ("changes", format!("{} in epoch {}", fleet.seq, fleet.epoch)),
    ];
    if !fleet.claimed {
        lines.push(("owner", "nobody yet; run `berth fleet init`".into()));
    }
    for authority in &fleet.authorities {
        let protection = keys::protection(authority.assurance);
        let line = format!("{} {protection} {}", authority.name, authority.key);
        lines.push(("authority", line));
    }
    output::fields(&lines)
}

/// Whether anybody could reach the home node with only what the roster says.
fn can_be_reached(roster: &Roster) -> bool {
    let home = roster.node(&roster.home());
    let has_address = home.is_some_and(|home| !home.addrs.is_empty());
    has_address || roster.relays().any(|relay| !relay.disabled)
}
