use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use roost_api::{AcceptInvite, KeyPath, NoBody, NoPath, NoQuery, RevokeQuery, ops};
use roost_auth::{Signed, Signer as _, SignerId, SoftwareKey};
use roost_client::{
    Client, ClientError, Context, Destination, KeyKind, Selection, load_key, verify_roster,
};
use roost_fleet_core::{InviteAccept, InviteGrant, InviteKind, InviteToken, Roster};
use roost_types::{FleetId, Name, NodeId};
use serde_json::json;

use crate::{
    app::App,
    context::{must_exist, select_new},
    exit::usage,
    fleet::{FleetAddress, read_invite},
    keys,
    object::deleted,
    output,
};

#[derive(Debug, clap::Args)]
pub struct Login {
    /// `-`, which reads an invite from standard input, where nobody else sees it.
    #[arg(conflicts_with = "at")]
    invite: Option<String>,
    /// Log in without an invite, with a key that the fleet has already. This is what
    /// `roost fleet address` printed on a node of the fleet.
    #[arg(long, value_name = "ADDRESS", requires_all = ["user", "device_key"])]
    at: Option<FleetAddress>,
    /// Whose device this is.
    #[arg(long, requires = "at")]
    user: Option<Name>,
    /// The private key of this device. A copy of it is kept with the context.
    #[arg(long, value_name = "FILE", requires = "at")]
    device_key: Option<PathBuf>,
    /// Another address of the node, such as a forwarded port.
    #[arg(long, value_name = "IP:PORT", requires = "at")]
    direct: Vec<SocketAddr>,
    /// What this device calls the fleet.
    #[arg(long, default_value = "home")]
    name: Name,
    /// The name of this device in the fleet. Its host name when absent.
    #[arg(long)]
    device: Option<Name>,
}

#[derive(Debug, clap::Args)]
pub struct Logout {
    /// The fleet to forget, by the name of its context. The current one when absent.
    name: Option<Destination>,
    /// Also tell the fleet to refuse this device's key from now on.
    #[arg(long)]
    revoke: bool,
}

const NO_INVITE: &str = "logging in needs an invite. On a device that is logged in, or on the \
home node, run\n\n  roost fleet invite device";

pub async fn login(app: &App, options: Login) -> anyhow::Result<()> {
    if let (Some(at), Some(user), Some(key)) = (options.at, options.user, options.device_key) {
        let (name, direct) = (options.name, options.direct);
        return login_at(app, at, user, &key, name, &direct).await;
    }
    let Some(invite) = &options.invite else {
        let user = keys::user_name().map(|user| format!(" --user {user}"));
        return Err(usage(format!(
            "{NO_INVITE}{}\n\nand then run `roost login -` here and paste what it prints",
            user.unwrap_or_default()
        )));
    };
    let invite = read_invite(invite)?;
    let grant = invite.grant.peek_unverified()?;
    let InviteKind::Device { user, .. } = &grant.kind else {
        return Err(usage(
            "this invite is for a node; run `roost fleet join` on the node",
        ));
    };
    check_new(app, &grant.fleet, &options.name)?;
    let device = options.device.map_or_else(keys::device_name, Ok)?;
    let file = keys::device_file(&app.contexts, &grant.fleet);
    let (key, new) = keys::make_or_load(&file)?;
    let accepted = accept(app, &invite, &grant, device, &key).await;
    let roster = match accepted {
        Ok(roster) => roster,
        Err(error) => {
            // Nobody knows the key after a refusal. After a lost answer the fleet may.
            if new && error.problem().is_some() {
                keys::delete(&app.contexts, &file)?;
            }
            return Err(error).context("the invite was not accepted");
        }
    };
    keys::check_member(&roster, &key, &user.name)?;
    let context = keys::context(
        options.name,
        grant.fleet,
        user.name.clone(),
        KeyKind::Device,
        file,
    );
    save(app, context, &roster, None)
}

/// The first administrator of a node that was set up from a file has a key and no invite.
async fn login_at(
    app: &App,
    at: FleetAddress,
    user: Name,
    key: &Path,
    name: Name,
    direct: &[SocketAddr],
) -> anyhow::Result<()> {
    check_new(app, &at.fleet, &name)?;
    let key = load_key(key)?;
    let node = at.node.node;
    let file = keys::device_file(&app.contexts, &at.fleet);
    let mut context = keys::context(name, at.fleet, user, KeyKind::Device, file);
    context.relays = at.node.relays.clone();
    context.nodes = vec![at.node];
    context.nodes[0].direct.extend(direct);
    let new = keys::keep(&context.signer.file, &key)?;
    let roster = async {
        let client = Client::fleet(&context, app.options()).await?;
        let roster = client.roster().await;
        client.close().await;
        anyhow::Ok(roster?)
    };
    let roster = roster.await.and_then(|roster| {
        keys::check_member(&roster, &key, &context.user)?;
        Ok(roster)
    });
    if roster.is_err() && new {
        keys::delete(&app.contexts, &context.signer.file)?;
    }
    save(app, context, &*roster?, Some((node, direct)))
}

/// One context for one fleet, so it is always clear which key is in use.
fn check_new(app: &App, fleet: &FleetId, name: &Name) -> anyhow::Result<()> {
    // Selecting the new context must be possible before a one-use invite is consumed.
    app.contexts.current()?;
    let contexts = app.contexts.list()?;
    for known in &contexts {
        if known.fleet == *fleet {
            bail!("this device is logged in to that fleet as {}", known.name);
        }
    }
    keys::check_name(&contexts, name, "--name")
}

fn save(
    app: &App,
    mut context: Context,
    roster: &Roster,
    addresses: Option<(NodeId, &[SocketAddr])>,
) -> anyhow::Result<()> {
    context.update(roster)?;
    app.contexts.put(&context)?;
    if let Some((node, addresses)) = addresses {
        (app.contexts).add_addresses(&context.name, node, addresses)?;
    }
    app.contexts.refresh(&context.name, roster)?;
    let selected = select_new(app, &context.name)?;
    trusted(app, &context, roster, selected)
}

async fn accept(
    app: &App,
    invite: &InviteToken,
    grant: &InviteGrant,
    device: Name,
    key: &SoftwareKey,
) -> Result<Roster, ClientError> {
    let unusable = |error: &dyn std::fmt::Display| {
        ClientError::Context(format!("the invite cannot be used: {error}"))
    };
    let one_time =
        SoftwareKey::from_secret(invite.secret.expose()).map_err(|error| unusable(&error))?;
    let accept = InviteAccept {
        invite: grant.id,
        name: device,
        sign_key: key.public(),
        transport_key: None,
        arch: None,
    };
    let body = AcceptInvite {
        invite: invite.grant.clone(),
        accept: Signed::sign(&accept, &one_time)?,
        // Only a node listens somewhere.
        addrs: Vec::new(),
    };
    let client = Client::invited(invite, app.options()).await?;
    let page = client.call(&ops::INVITE_ACCEPT, NoPath {}, NoQuery {}, body);
    let page = page.await;
    client.close().await;
    // The invite pins the fleet, so another fleet cannot answer in its place.
    let chain = verify_roster(Some(grant.fleet), page?)?;
    Ok(chain.roster().clone())
}

/// The fleet has to know this device as the user that the invite named.
fn trusted(app: &App, context: &Context, roster: &Roster, selected: bool) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(context);
    }
    let Context { user, name, .. } = context;
    output::line(if selected {
        format!("logged in as {user}; the current context is {name}")
    } else {
        format!("logged in as {user}; the context of the fleet is {name}")
    })?;
    output::line("")?;
    output::line("this device now trusts")?;
    let mut lines = vec![("fleet", context.fleet.to_string())];
    for (key, authority) in roster.authorities() {
        let protection = keys::protection(authority.assurance);
        lines.push((
            "authority",
            format!("{} {protection} {key}", authority.name),
        ));
    }
    for node in roster.nodes() {
        let home = if node.id == roster.home() {
            " (home)"
        } else {
            ""
        };
        lines.push(("node", format!("{} {}{home}", node.name, node.id)));
    }
    output::fields(&lines)
}

pub async fn logout(app: &App, options: Logout) -> anyhow::Result<()> {
    let name = fleet_to_forget(app, options.name)?;
    must_exist(app, &name)?;
    let context = app.contexts.get(&name)?;
    let was_selected = app.contexts.current()? == Some(Destination::Fleet(name.clone()));
    if options.revoke {
        revoke_own_key(app, &context).await?;
    }
    app.contexts.delete(&name)?;
    let is_token = context.signer.kind == KeyKind::Token;
    // The key of a token is a file that the user chose, and may be in use elsewhere.
    let key_deleted = !is_token && keys::delete(&app.contexts, &context.signer.file)?;
    let authority = keys::authority_file(&app.contexts, &context.fleet);
    if authority.exists() {
        output::note(format!(
            "the authority key of the fleet is still here: {}",
            authority.display()
        ));
    }
    report(app, &name, &context.fleet, key_deleted)?;
    if !options.revoke && !is_token {
        output::note(
            "the fleet still knows this device; `roost fleet revoke` on another device ends that",
        );
    }
    if was_selected {
        output::note(
            "nothing is selected now; `roost context list` shows what there is, and `roost context \
             use NAME` selects it",
        );
    }
    Ok(())
}

fn fleet_to_forget(app: &App, asked: Option<Destination>) -> anyhow::Result<Name> {
    let here = match asked {
        Some(asked) => {
            app.contexts.check(&asked)?;
            match asked {
                Destination::Fleet(name) => return Ok(name),
                here => here.to_string(),
            }
        }
        None => {
            let choice = app.choice_in_use()?;
            match choice
                .ok_or_else(|| usage("no context is in use"))?
                .selection
            {
                Selection::Context(name) => return Ok(name),
                here => here.label(),
            }
        }
    };
    Err(usage(format!(
        "{here} is no fleet, so there is nothing to log out of; name one that `roost context list` \
         shows"
    )))
}

fn report(app: &App, name: &Name, fleet: &FleetId, key_deleted: bool) -> anyhow::Result<()> {
    if app.is_json() {
        let done = json!({ "context": name, "fleet": fleet, "keyDeleted": key_deleted });
        return output::json(&done);
    }
    deleted(app, "context", name.as_str(), false)
}

async fn revoke_own_key(app: &App, context: &Context) -> anyhow::Result<()> {
    let client = Client::fleet(context, app.options()).await?;
    let key: SignerId = client.signer().context("a fleet client has a key")?;
    let query = RevokeQuery::default();
    let revoked = client.call(&ops::KEY_REVOKE, KeyPath { key }, query, NoBody);
    let revoked = revoked.await;
    client.close().await;
    revoked.context("the fleet did not revoke this device, so it stays logged in")?;
    Ok(())
}
