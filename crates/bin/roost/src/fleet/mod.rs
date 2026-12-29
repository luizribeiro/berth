//! Members of the fleet, and the keys that decide about them.

mod address;
mod authority;
mod home;
mod init;
mod invite;
mod revoke;

use std::io::{self, BufRead as _, IsTerminal as _, Read as _};

use roost_api::{
    AppendChange, Fleet, JoinFleet, ListQuery, NamePath, NoBody, NoPath, NoQuery, ProblemCode,
    Relay, RelaySpec, RosterHead, UnreachableNode, ops,
};
use roost_auth::{Signed, SoftwareKey};
use roost_client::{Client, ClientError, Survey, Told};
use roost_fleet_core::{ChainStore, Change, InviteToken, Origin, Roster, RosterOp};
use roost_types::{Name, NodeId, UnixMillis};
use serde::Serialize;

pub use address::FleetAddress;

use crate::{
    app::App,
    exit::usage,
    keys,
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
    parse, settings,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Become the first administrator of a new node.
    Init(init::Init),
    /// Show the fleet, and the keys that it trusts.
    Status,
    /// Show how a device with a key of the fleet reaches this node, for `roost login --at`.
    Address,
    /// Let a node or a device into the fleet.
    #[command(subcommand)]
    Invite(invite::Command),
    /// Move this node into the fleet that made the invite.
    Join {
        /// `-`, which reads the invite from standard input, where nobody else sees it.
        invite: String,
        /// The name of the node in the fleet.
        #[arg(long)]
        name: Option<Name>,
    },
    /// Say which relays the fleet uses.
    #[command(subcommand)]
    Relay(RelayCommand),
    /// Shut a lost device, token or node out at once, even when the home node is gone.
    Revoke(revoke::Revoke),
    /// Manage the keys that decide who belongs to the fleet.
    #[command(subcommand)]
    Authority(authority::Command),
    /// Show the defaults and limits for all VMs of the fleet, or change them.
    Settings(settings::OfFleet),
    /// Manage the node that keeps the fleet's policy.
    #[command(subcommand)]
    Home(home::Command),
}

#[derive(Debug, clap::Subcommand)]
pub enum RelayCommand {
    /// List the relays.
    List,
    /// Show one relay.
    Show { name: Name },
    /// Add a relay, or change one.
    Set {
        name: Name,
        /// Such as `https://relay.example.org`.
        #[arg(long)]
        url: Option<String>,
        /// An address of the relay, for clients that cannot look its name up. Replaces the known
        /// ones.
        #[arg(long, value_name = "ADDRESS")]
        host_hint: Vec<std::net::IpAddr>,
        /// The node that runs the relay, if it is one of the fleet's.
        #[arg(long)]
        node: Option<Name>,
        #[arg(long, value_name = "true|false")]
        disabled: Option<bool>,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Remove a relay.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::{bind, under};
    let relays = RELAYS.bindings();
    let mut bindings = vec![
        bind("init", &ops::FLEET_CLAIM)
            .needs(&ops::FLEET_GET)
            .needs(&ops::ROSTER_GET),
        bind("status", &ops::FLEET_GET).needs(&ops::ROSTER_GET),
        bind("address", &ops::FLEET_GET).needs(&ops::ROSTER_GET),
        bind("join", &ops::FLEET_JOIN),
        bind("revoke", &ops::ROSTER_APPEND)
            .and(&ops::KEY_REVOKE)
            .needs(&ops::ROSTER_GET)
            .needs(&ops::FLEET_GET)
            .note(
                "with the authority key it signs the removal and tells every node, and without it \
                 the home node decides about a key",
            ),
        settings::fleet_binding(),
        bind("home.set", &ops::ROSTER_APPEND).needs(&ops::ROSTER_GET),
    ];
    bindings.extend(under("invite", invite::bindings()));
    bindings.extend(under("relay", relays));
    bindings.extend(under("authority", authority::bindings()));
    bindings
}

const RELAYS: Kind<Relay> = Kind::new("relay");

impl Row for Relay {
    const HEADER: &'static [&'static str] = &["NAME", "URL", "NODE", "ADDRESSES", "DISABLED"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            self.spec.url.clone(),
            output::maybe(self.spec.node.as_ref()),
            output::joined(&self.spec.host_hints),
            output::yes(self.spec.disabled),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Init(options) => init::init(app, options).await,
        Command::Status => status(app).await,
        Command::Address => address::show(app).await,
        Command::Invite(command) => invite::run(app, command).await,
        Command::Join { invite, name } => join(app, &invite, name).await,
        Command::Relay(command) => relay(app, command).await,
        Command::Revoke(options) => revoke::revoke(app, options).await,
        Command::Authority(command) => authority::run(app, command).await,
        Command::Settings(options) => settings::of_fleet(app, options).await,
        Command::Home(home::Command::Set(options)) => home::set(app, options).await,
    }
}

async fn status(app: &App) -> anyhow::Result<()> {
    let client = app.client().await?;
    let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
    let fleet = fleet.await?;
    if let Some(context) = client.context() {
        app.refresh(&client, &context.name).await?;
    }
    let is_member = client.roster().await?.node(&fleet.node).is_some();
    print(app, &fleet, is_member)
}

fn print(app: &App, fleet: &Fleet, is_member: bool) -> anyhow::Result<()> {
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
    if !is_member {
        let gone = "no, the fleet removed this node; with a new invite it can join again";
        lines.push(("member", gone.into()));
    }
    if !fleet.claimed {
        lines.push(("owner", "nobody yet; run `roost fleet init`".into()));
    }
    for authority in &fleet.authorities {
        let protection = keys::protection(authority.assurance);
        let line = format!("{} {protection} {}", authority.name, authority.key);
        lines.push(("authority", line));
    }
    output::fields(&lines)
}

/// Reads an invite from standard input. Every user of the machine can read an argument.
pub fn read_invite(argument: &str) -> anyhow::Result<InviteToken> {
    const MAX: u64 = 64 << 10;
    if argument != "-" {
        return Err(usage(
            "whoever lists the processes of this machine can read an argument, so give `-` in place \
             of the invite, and paste it when the command waits for it",
        ));
    }
    let stdin = io::stdin();
    let text = zeroize::Zeroizing::new(if stdin.is_terminal() {
        eprint!("Paste the invite and press Enter: ");
        let mut line = String::new();
        stdin.lock().take(MAX).read_line(&mut line)?;
        line
    } else {
        parse::read("-".as_ref(), MAX)?
    });
    text.parse()
        .map_err(|error| usage(format!("the invite cannot be read: {error}")))
}

async fn join(app: &App, invite: &str, name: Option<Name>) -> anyhow::Result<()> {
    let invite = read_invite(invite)?.to_text().to_string();
    let client = app.client().await?;
    let body = JoinFleet { invite, name };
    let fleet = client.call(&ops::FLEET_JOIN, NoPath {}, NoQuery {}, body);
    print(app, &fleet.await?, true)
}

async fn relay(app: &App, command: RelayCommand) -> anyhow::Result<()> {
    match command {
        RelayCommand::List => RELAYS.list(app, ListQuery::default()).await,
        RelayCommand::Show { name } => RELAYS.show(app, NamePath { name }, None).await,
        RelayCommand::Set {
            name,
            url,
            host_hint,
            node,
            disabled,
            file,
            write,
        } => {
            let file: Option<RelaySpec> = file.read()?;
            let edit = |current: Option<RelaySpec>| {
                let mut spec = match (file.or(current), &url) {
                    (Some(spec), _) => spec,
                    (None, Some(url)) => RelaySpec {
                        url: url.clone(),
                        host_hints: Vec::new(),
                        node: None,
                        disabled: false,
                    },
                    (None, None) => return Err(usage("a new relay needs --url")),
                };
                spec.url = url.unwrap_or(spec.url);
                if !host_hint.is_empty() {
                    spec.host_hints = host_hint;
                }
                spec.node = node.or(spec.node);
                spec.disabled = disabled.unwrap_or(spec.disabled);
                Ok(spec)
            };
            (RELAYS.change(app, NamePath { name }, None, &write, edit)).await
        }
        RelayCommand::Delete { name, options } => {
            RELAYS.delete(app, NamePath { name }, None, &options).await
        }
    }
}

/// Signs what comes next in the chain. Checked here first, so nothing that the fleet would refuse
/// is ever signed and sent.
fn next_change(
    chain: &ChainStore,
    authority: &SoftwareKey,
    op: RosterOp,
) -> anyhow::Result<Signed<Change>> {
    // A clock that is behind must not date the change before the one that it follows.
    let last = chain.changes().last();
    let last = last.map(Signed::peek_unverified).transpose()?;
    let at = parse::now().max(last.map_or(UnixMillis(0), |change| change.at));
    let change = chain.roster().next(op, at, Origin::Authority);
    let change = Signed::sign(&change, authority)?;
    chain.clone().append(change.clone())?;
    Ok(change)
}

/// The roster by the word of every node, because the one that answers first can be the stolen one.
pub async fn survey(client: &Client) -> anyhow::Result<Survey> {
    let survey = client.survey().await.map_err(|error| {
        let disputed = matches!(error, ClientError::Disputed(..));
        let error = anyhow::Error::from(error);
        if disputed {
            return error.context(
                "nothing was changed; ask every node with `roost --via NODE fleet status`, and \
                 then name the one that you trust with --via",
            );
        }
        error
    })?;
    if let Some(node) = &client.options().node {
        output::note(format!("only the changes that node {node} knows are used"));
    }
    if client.context().is_none() && survey.chain.roster().nodes().count() > 1 {
        output::note(
            "only the node behind this socket is asked and told; with a saved context every node is",
        );
    }
    Ok(survey)
}

/// For people and scripts, the nodes that did not answer.
fn silent(survey: &Survey) -> Vec<UnreachableNode> {
    let roster = survey.chain.roster();
    let of = |(id, error): &(NodeId, ClientError)| {
        Some(UnreachableNode {
            id: *id,
            name: roster.node(id)?.name.clone(),
            reason: error.to_string(),
        })
    };
    survey.silent.iter().filter_map(of).collect()
}

#[derive(Debug, Serialize)]
struct Refusal {
    id: NodeId,
    /// Absent for a node that has left the roster.
    name: Option<Name>,
    reason: String,
}

/// The nodes that answered and did not take what an authority signed. A person is told, too.
fn refusals(survey: &Survey, told: &Told) -> Vec<Refusal> {
    let of = |(id, error): &(NodeId, ClientError)| Refusal {
        id: *id,
        name: survey.chain.roster().node(id).map(|node| node.name.clone()),
        reason: error.to_string(),
    };
    let refused: Vec<_> = told.refused.iter().map(of).collect();
    for Refusal { id, name, reason } in &refused {
        let name = name
            .as_ref()
            .map_or_else(|| id.to_string(), Name::to_string);
        output::warn(format!("{name} did not take it from this device: {reason}"));
    }
    refused
}

/// What a change by an authority came to.
struct Decided {
    head: RosterHead,
    accepted: Vec<NodeId>,
    unreachable: Vec<UnreachableNode>,
    refused: Vec<Refusal>,
}

/// Adds a change as an authority, by the word of every node and at every node, because the one that
/// answers first can be the stolen one. Signs it again when another change was faster.
async fn decide(
    client: &Client,
    authority: &SoftwareKey,
    op: &RosterOp,
) -> anyhow::Result<Decided> {
    const ATTEMPTS: usize = 3;
    let mut attempt = 1;
    loop {
        let survey = client.survey().await?;
        let change = next_change(&survey.chain, authority, op.clone())?;
        let head = head_with(&change)?;
        match client
            .tell(&survey, None, &[AppendChange::Change(change)])
            .await
        {
            Err(ClientError::Api(problem))
                if attempt < ATTEMPTS
                    && matches!(
                        problem.code,
                        ProblemCode::Conflict | ProblemCode::PreconditionFailed
                    ) =>
            {
                attempt += 1;
            }
            told => {
                let told = told?;
                let refused = refusals(&survey, &told);
                let unreachable = silent(&survey);
                output::unreachable(&unreachable);
                return Ok(Decided {
                    head,
                    accepted: told.accepted,
                    unreachable,
                    refused,
                });
            }
        }
    }
}

/// Where the roster is once it has this change.
fn head_with(change: &Signed<Change>) -> anyhow::Result<RosterHead> {
    let content = change.peek_unverified()?;
    Ok(RosterHead {
        epoch: content.epoch,
        seq: content.seq,
        head: change.digest(),
    })
}

/// Whether anybody could reach the home node with only what the roster says.
fn can_be_reached(roster: &Roster) -> bool {
    let home = roster.node(&roster.home());
    let has_address = home.is_some_and(|home| !home.addrs.is_empty());
    has_address || roster.relays().any(|relay| !relay.disabled)
}
