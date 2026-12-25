use berth_api::{AppendChange, KeyPath, NoBody, NoPath, NoQuery, RevokeQuery, ops};
use berth_auth::{KeyDirectory as _, NodeRef, Signed, SignerId};
use berth_client::Client;
use berth_fleet_core::{Removed, Roster, Tombstone};
use berth_types::{InviteId, NodeId};
use serde_json::json;

use super::{refusals, silent, survey};
use crate::{
    app::App,
    exit::{failed, not_found, usage},
    keys::AuthorityOption,
    output, parse,
};

#[derive(Debug, clap::Args)]
pub struct Revoke {
    /// The name or the id of a device, a token or a node, or the id of an invite.
    target: String,
    #[command(flatten)]
    authority: AuthorityOption,
    /// Print the signed removal for a Nix configuration, and change nothing in the fleet.
    #[arg(long)]
    print: bool,
}

/// With the authority key any node takes the removal and passes it on, so every node but the
/// removed one is told. Without it the home node has to decide, and for keys only.
pub async fn revoke(app: &App, options: Revoke) -> anyhow::Result<()> {
    let client = app.client().await?;
    let survey = survey(&client).await?;
    let roster = survey.chain.roster();
    let what = resolve(roster, &options.target)?;
    let mut unreachable = Vec::new();
    let mut accepted = Vec::new();
    let mut refused = Vec::new();
    if let Some(key) = options.authority.find(&app.contexts, roster)? {
        let tombstone = Tombstone {
            fleet: roster.fleet_id(),
            what,
            at: parse::now(),
        };
        let tombstone = Signed::sign(&tombstone, &key)?;
        let change = AppendChange::Tombstone(tombstone.clone());
        if options.print {
            return output::json(&change);
        }
        let itself = match what {
            Removed::Node(node) => Some(node),
            Removed::Key(_) | Removed::Invite(_) => None,
        };
        let told = client.tell(&survey, itself, &[change]).await?;
        refused = refusals(&survey, &told);
        accepted = told.accepted;
        if let Some(context) = client.context() {
            let mut chain = survey.chain.clone();
            chain.bury(tombstone)?;
            if let Err(error) = app.contexts.refresh(&context.name, chain.roster()) {
                output::warn(format!(
                    "the context {} is unchanged: {error}",
                    context.name
                ));
            }
        }
        unreachable = silent(&survey);
        unreachable.retain(|node| Some(node.id) != itself);
        output::unreachable(&unreachable);
        if client.context().is_none() && itself.is_some() && itself == answering(&client).await {
            output::note(
                "that is the node that answers here; make sure that another node has heard of it",
            );
        }
    } else if options.print {
        return Err(usage("--print needs the fleet's authority key"));
    } else {
        ask_home(&client, roster.home(), what).await?;
    }
    if let Removed::Invite(invite) = what
        && !roster.invite_is_spent(&invite)
    {
        output::note(
            "nobody has used an invite with this id, and the fleet cannot tell whether there is one",
        );
    }
    if app.is_json() {
        output::json(&json!({
            "revoked": id(&what),
            "accepted": accepted,
            "unreachable": unreachable,
            "refused": refused,
        }))?;
    } else if refused.is_empty() {
        output::line(format!("revoked {} ({})", options.target, id(&what)))?;
    } else {
        output::line(format!(
            "only {} of {} nodes that answer took the removal of {} ({})",
            accepted.len(),
            accepted.len() + refused.len(),
            options.target,
            id(&what)
        ))?;
    }
    if what == Removed::Node(roster.home()) {
        output::note("that was the home node; choose another with `berth fleet home set NODE`");
    }
    if client.signer().is_some_and(|me| what == Removed::Key(me)) {
        output::note("that was the key of this device; it can do nothing in this fleet any more");
    }
    // The one that took it can be the stolen one, which keeps it to itself.
    if !refused.is_empty() {
        return Err(failed());
    }
    Ok(())
}

/// `None` if it does not say, as a node may that was just shut out.
async fn answering(client: &Client) -> Option<NodeId> {
    let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
    fleet.await.ok().map(|fleet| fleet.node)
}

/// Asks the home itself, because a stolen node in between could say that it is done.
async fn ask_home(client: &Client, home: NodeId, what: Removed) -> anyhow::Result<()> {
    let Removed::Key(key) = what else {
        return Err(usage(
            "only the fleet's authority key can do this at once; say with --authority-key FILE \
             where it is, or use `berth node remove` or `berth fleet invite revoke`",
        ));
    };
    let chosen = client.options().node;
    let client = match client.context() {
        Some(_) => &client.at(&NodeRef::Id(chosen.unwrap_or(home))).await?,
        None => client,
    };
    let query = RevokeQuery::default();
    (client.call(&ops::KEY_REVOKE, KeyPath { key }, query, NoBody)).await?;
    Ok(())
}

fn id(what: &Removed) -> String {
    match what {
        Removed::Node(id) => id.to_string(),
        Removed::Key(id) => id.to_string(),
        Removed::Invite(id) => id.to_string(),
    }
}

/// Never guesses: a name that means two things is refused.
fn resolve(roster: &Roster, target: &str) -> anyhow::Result<Removed> {
    if let Ok(key) = target.parse::<SignerId>() {
        let (is_known, what) = match key {
            SignerId::Node(node) => (roster.node(&node).is_some(), Removed::Node(node)),
            key => (roster.key(&key).is_some(), Removed::Key(key)),
        };
        // Not all nodes may have heard of an earlier removal.
        if is_known || roster.buried().contains(&what) {
            return Ok(what);
        }
        return Err(not_found(format!("no node that answers knows {key}")));
    }
    if let Ok(invite) = target.parse::<InviteId>() {
        return Ok(Removed::Invite(invite));
    }
    let policy = roster.policy();
    let named = |name: &berth_types::Name| name.as_str() == target;
    let devices = policy.devices.iter().filter(|(name, _)| named(name));
    let tokens = policy.tokens.iter().filter(|(name, _)| named(name));
    let nodes = roster.nodes().filter(|node| named(&node.name));
    let found: Vec<_> = devices
        .map(|(_, device)| Removed::Key(SignerId::Device(device.spec.id())))
        .chain(tokens.map(|(_, token)| Removed::Key(SignerId::Token(token.spec.id()))))
        .chain(nodes.map(|node| Removed::Node(node.id)))
        .collect();
    match found[..] {
        [] => Err(not_found(format!(
            "the fleet has no device, token or node named {target}"
        ))),
        [one] => Ok(one),
        _ => {
            let ids = output::joined(found.iter().map(id));
            Err(usage(format!(
                "{target} is the name of several things; give one of {ids}"
            )))
        }
    }
}
