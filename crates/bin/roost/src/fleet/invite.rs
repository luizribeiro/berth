use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context as _, bail};
use roost_api::{CreateInvite, Invite, InvitePath, InviteSummary, NoBody, NoPath, NoQuery, ops};
use roost_auth::{PolicyKind, Signed, Signer as _, SoftwareKey};
use roost_client::{Client, node_address};
use roost_fleet_core::{InviteGrant, InviteKind, InviteToken, Roster, SecretBytes};
use roost_types::{InviteId, Name};
use serde_json::json;

use super::can_be_reached;
use crate::{
    app::App,
    exit::usage,
    keys::{self, AuthorityOption},
    object::deleted,
    output::{self, Row},
    parse::{self, LabelOptions},
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Invite a machine that will run VMs. It cannot give itself labels.
    Node {
        #[command(flatten)]
        labels: LabelOptions,
        /// Put the node into a pool.
        #[arg(long)]
        pool: Vec<Name>,
        /// Run only VMs that name the node.
        #[arg(long)]
        explicit_only: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Invite a device of a person.
    Device {
        /// Whose device it is. Yours, when absent.
        #[arg(long)]
        user: Option<Name>,
        /// The device can do nothing that this role lacks, whatever its user may do.
        #[arg(long, value_name = "ROLE")]
        ceiling: Option<Name>,
        #[command(flatten)]
        options: Options,
    },
    /// List the invites.
    List,
    /// Make an invite useless. Whoever used it already stays; see `roost fleet revoke`.
    Revoke { invite: InviteId },
}

#[derive(Debug, clap::Args)]
pub struct Options {
    /// How long the invite can be used.
    #[arg(long, value_parser = parse::duration, default_value = "1h")]
    expires: Duration,
    #[command(flatten)]
    authority: AuthorityOption,
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::bind;
    vec![
        bind("fleet.invite.node", &ops::INVITE_CREATE),
        bind("fleet.invite.device", &ops::INVITE_CREATE),
        bind("fleet.invite.list", &ops::INVITE_LIST),
        bind("fleet.invite.revoke", &ops::INVITE_DELETE),
    ]
}

impl Row for Invite {
    const HEADER: &'static [&'static str] = &["ID", "FOR", "STATE", "UNTIL"];

    fn cells(&self) -> Vec<String> {
        let whom = match &self.kind {
            InviteSummary::Node { pools, .. } if pools.is_empty() => "a node".into(),
            InviteSummary::Node { pools, .. } => format!("a node in {}", output::joined(pools)),
            InviteSummary::Device { user, .. } => format!("a device of {user}"),
            InviteSummary::Unknown => "unknown".into(),
        };
        vec![
            self.id.to_string(),
            whom,
            self.state.to_string(),
            output::time(self.not_after),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Node {
            labels,
            pool,
            explicit_only,
            options,
        } => {
            let kind = InviteKind::Node {
                labels: labels.labels(),
                pools: pool.into_iter().collect(),
                explicit_only,
            };
            let client = app.client().await?;
            let roster = client.roster().await?;
            invite(app, &client, &roster, kind, &options).await
        }
        Command::Device {
            user,
            ceiling,
            options,
        } => {
            let client = app.client().await?;
            let roster = client.roster().await?;
            let user = match user.or(who_am_i(app, &client, &roster)?) {
                Some(user) => user,
                None => return Err(usage("say with --user whose device it is")),
            };
            let role = |name| keys::named(&roster, PolicyKind::Role, &name);
            let kind = InviteKind::Device {
                user: keys::named(&roster, PolicyKind::User, &user)?,
                roles_ceiling: ceiling.map(role).transpose()?,
            };
            invite(app, &client, &roster, kind, &options).await
        }
        Command::List => {
            let client = app.client().await?;
            let list = client.call(&ops::INVITE_LIST, NoPath {}, NoQuery {}, NoBody);
            output::list(&list.await?, app.format())
        }
        Command::Revoke { invite } => {
            let client = app.client().await?;
            let path = InvitePath { invite };
            (client.call(&ops::INVITE_DELETE, path, NoQuery {}, NoBody)).await?;
            deleted(app, "invite", &invite.to_string(), false)
        }
    }
}

/// The user of the context in use. A socket says nothing about users, but whoever is one of this
/// fleet here has a context that does.
fn who_am_i(app: &App, client: &Client, roster: &Roster) -> anyhow::Result<Option<Name>> {
    if let Some(context) = client.context() {
        return Ok(Some(context.user.clone()));
    }
    let contexts = app.contexts.list()?.into_iter();
    let ours = contexts.filter(|context| context.fleet == roster.fleet_id());
    let mut users: BTreeSet<_> = ours.map(|context| context.user).collect();
    let user = users.pop_first();
    Ok(user.filter(|_| users.is_empty()))
}

async fn invite(
    app: &App,
    client: &Client,
    roster: &Roster,
    kind: InviteKind,
    options: &Options,
) -> anyhow::Result<()> {
    if !can_be_reached(roster) {
        bail!("nobody could use an invite: the home node has no address and the fleet no relay");
    }
    let is_node = matches!(kind, InviteKind::Node { .. });
    let approver = if is_node {
        // Only an authority may let a node in, and this says so before anything is signed.
        options.authority.load(&app.contexts, roster)?
    } else {
        (options.authority).approver(&app.contexts, client, roster)?
    };
    let one_time = SoftwareKey::generate(&mut rand::rng());
    let grant = InviteGrant {
        fleet: roster.fleet_id(),
        id: InviteGrant::id_of(&one_time.public()),
        kind,
        key: one_time.public(),
        not_after: parse::later(options.expires),
    };
    let grant = Signed::sign(&grant, &approver)?;
    let home = roster
        .node(&roster.home())
        .context("the home node is gone")?;
    let home = node_address(roster, home);
    let token = InviteToken {
        grant: grant.clone(),
        secret: SecretBytes::new(one_time.to_secret().to_vec()),
        relays: home.relays.clone(),
        home,
    };
    let body = CreateInvite { invite: grant };
    let invite = client.call(&ops::INVITE_CREATE, NoPath {}, NoQuery {}, body);
    let invite = invite.await?;
    let text = token.to_text();
    if app.is_json() {
        return output::json(&json!({ "token": *text, "invite": invite }));
    }
    output::line(&*text)?;
    let command = if is_node { "fleet join" } else { "login" };
    output::explain(format!(
        "\nRun `roost {command} -` there and paste it. It works once, until {}. Whoever has it can \
         use it, so do not leave it lying around.",
        output::time(invite.not_after)
    ));
    Ok(())
}
