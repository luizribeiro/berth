use std::path::PathBuf;

use anyhow::bail;
use berth_api::{ClaimFleet, Fleet, NewKey, NoBody, NoPath, NoQuery, ops};
use berth_auth::{PublicKey, Signer as _};
use berth_client::KeyKind;
use berth_fleet_core::Assurance;
use berth_types::{FleetId, Name};
use serde::Serialize;

use super::can_be_reached;
use crate::{app::App, exit::usage, keys, output};

#[derive(Debug, clap::Args)]
pub struct Init {
    /// Your name in the fleet. Your user name when absent.
    #[arg(long)]
    user: Option<Name>,
    /// The name of this device. Its host name when absent.
    #[arg(long)]
    device: Option<Name>,
    /// What this device calls the fleet.
    #[arg(long, default_value = "home")]
    name: Name,
    /// Where to put the authority key, such as a file on a USB stick.
    #[arg(long, value_name = "FILE")]
    authority_file: Option<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Initialized {
    fleet: FleetId,
    user: Name,
    context: Name,
    /// Whether `context` is what commands use from now on.
    current: bool,
    authority: KeyFile,
    device: KeyFile,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyFile {
    file: PathBuf,
    public_key: PublicKey,
}

pub async fn init(app: &App, options: Init) -> anyhow::Result<()> {
    let user = options.user.or_else(keys::user_name);
    let user = user.ok_or_else(|| usage("say with --user who you are"))?;
    let device_name = options.device.map_or_else(keys::device_name, Ok)?;
    let client = app.client().await?;
    let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
    let fleet = fleet.await?;
    keys::check_name(&app.contexts, &options.name, "--name")?;

    let authority_file = options
        .authority_file
        .map(std::path::absolute)
        .transpose()?
        .unwrap_or_else(|| keys::authority_file(&app.contexts, &fleet.id));
    let device_file = keys::device_file(&app.contexts, &fleet.id);
    if client.roster().await?.node(&fleet.node).is_none() {
        bail!("the fleet has removed this node; with a new invite it can join again");
    }
    if fleet.claimed && !(authority_file.exists() && device_file.exists()) {
        bail!(
            "somebody already is the administrator of this fleet; ask them for \
             `berth fleet invite device --user {user}`"
        );
    }
    let (authority, _) = keys::make_or_load(&authority_file)?;
    let (device, _) = keys::make_or_load(&device_file)?;
    // The first attempt may have worked without this device hearing of it.
    if !is_claimed_by(&fleet, &authority.public())? {
        let new = |name: Name, key: PublicKey| NewKey {
            name,
            public_key: key,
            assurance: Assurance::Software,
        };
        let claim = ClaimFleet {
            user: user.clone(),
            authority: new("root".parse()?, authority.public()),
            device: new(device_name, device.public()),
        };
        (client.call(&ops::FLEET_CLAIM, NoPath {}, NoQuery {}, claim)).await?;
    }

    let roster = client.roster().await?;
    if roster.fleet_id() != fleet.id || !roster.authorities().contains_key(&authority.public()) {
        bail!("the node said yes, and its roster does not have the new authority");
    }
    keys::check_member(&roster, &device, &user)?;
    let name = options.name;
    let mut context = keys::context(
        name,
        fleet.id,
        user.clone(),
        KeyKind::Device,
        device_file.clone(),
    );
    context.update(&roster)?;
    app.contexts.put(&context)?;
    app.contexts.refresh(&context.name, &roster)?;
    // A context that leads nowhere would break every command on this device.
    let current = can_be_reached(&roster);
    if current {
        app.contexts.set_current(&context.name)?;
    }
    print(
        app,
        &Initialized {
            fleet: fleet.id,
            user,
            context: context.name,
            current,
            authority: KeyFile {
                file: authority_file,
                public_key: authority.public(),
            },
            device: KeyFile {
                file: device_file,
                public_key: device.public(),
            },
        },
    )
}

/// Whether the fleet already has this authority. An error if it has another owner.
fn is_claimed_by(fleet: &Fleet, authority: &PublicKey) -> anyhow::Result<bool> {
    let ours = (fleet.authorities.iter()).any(|known| known.key == *authority);
    if fleet.claimed && !ours {
        bail!("somebody else already is the administrator of this fleet");
    }
    Ok(fleet.claimed)
}

fn print(app: &App, done: &Initialized) -> anyhow::Result<()> {
    if app.is_json() {
        output::json(done)?;
    } else {
        output::fields(&[
            ("fleet", done.fleet.to_string()),
            ("user", done.user.to_string()),
            ("context", done.context.to_string()),
            ("authority key", done.authority.file.display().to_string()),
            ("device key", done.device.file.display().to_string()),
        ])?;
    }
    output::explain(format!(
        "\nMove the authority key offline now, for example onto a USB stick that you keep in a \
         drawer:\n  {}\nIt decides who belongs to the fleet, and you need it only to add or \
         remove members.\nThe device key stays here and signs your everyday commands.",
        done.authority.file.display()
    ));
    if !done.current {
        output::explain(format!(
            "\nNobody can reach this node from elsewhere yet: it listens on no address and the \
             fleet has no relay. Commands on this machine keep using its socket. Once it can be \
             reached, run `berth context use {}`.",
            done.context
        ));
    }
    Ok(())
}
