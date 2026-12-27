use std::fmt;

use anyhow::Context as _;
use berth_api::{AppendChange, KeyPath, NoBody, NoPath, NoQuery, RevokeQuery, ops};
use berth_auth::{NodeRef, Signed, SignerId};
use berth_client::Client;
use berth_fleet_core::{Removed, Roster, Tombstone};
use berth_types::{InviteId, Name, NodeId};
use serde::Serialize;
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
    /// Remove the devices and tokens too that it approved, and those that these approved. Whoever
    /// had a stolen device may have added some.
    #[arg(long, conflicts_with = "print")]
    with_approved: bool,
    /// Take back the approval of a key that nobody has added yet. From then on nobody can.
    #[arg(long, conflicts_with = "with_approved")]
    unused: bool,
}

/// A key that the removed one let in.
#[derive(Serialize)]
struct Approved {
    id: SignerId,
    name: Option<Name>,
}

impl fmt::Display for Approved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name} ({})", self.id),
            None => self.id.fmt(f),
        }
    }
}

/// With the authority key any node takes the removal and passes it on, so every node but the
/// removed one is told. Without it the home node has to decide, and for keys only.
pub async fn revoke(app: &App, options: Revoke) -> anyhow::Result<()> {
    let client = app.client().await?;
    let survey = survey(&client).await?;
    let roster = survey.chain.roster();
    let what = resolve(roster, &options.target, options.unused)?;
    let approved: Vec<_> = (survey.chain.approved_by(&what).into_iter())
        .map(|id| Approved {
            id,
            name: key_name(roster, &id),
        })
        .collect();
    let is_me = |id: &SignerId| client.signer() == Some(*id);
    let (also_revoked, still_work): (Vec<_>, Vec<_>) =
        (approved.into_iter()).partition(|key| options.with_approved && !is_me(&key.id));
    let mut removals = vec![what];
    removals.extend(also_revoked.iter().map(|key| Removed::Key(key.id)));
    // After its own removal this device can do nothing any more.
    removals.sort_by_key(|removed| matches!(removed, Removed::Key(id) if is_me(id)));
    let mut unreachable = Vec::new();
    let mut accepted = Vec::new();
    let mut refused = Vec::new();
    if let Some(key) = options.authority.find(&app.contexts, roster)? {
        let at = parse::now();
        let sign = |what: &Removed| {
            let tombstone = Tombstone {
                fleet: roster.fleet_id(),
                what: *what,
                at,
            };
            Signed::sign(&tombstone, &key)
        };
        if options.print {
            return output::json(&AppendChange::Tombstone(sign(&what)?));
        }
        let tombstones: Vec<_> = removals.iter().map(sign).collect::<Result<_, _>>()?;
        let records: Vec<_> = (tombstones.iter().cloned())
            .map(AppendChange::Tombstone)
            .collect();
        let itself = match what {
            Removed::Node(node) => Some(node),
            Removed::Key(_) | Removed::Invite(_) => None,
        };
        let told = client.tell(&survey, itself, &records).await?;
        refused = refusals(&survey, &told);
        accepted = told.accepted;
        if let Some(context) = client.context() {
            let mut chain = survey.chain.clone();
            for tombstone in tombstones {
                chain.bury(tombstone)?;
            }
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
        for (done, what) in removals.iter().enumerate() {
            let asked = ask_home(&client, roster.home(), *what, options.unused).await;
            asked.with_context(|| {
                let left = output::joined(&removals[done..]);
                match &removals[..done] {
                    [] => format!("still to revoke: {left}"),
                    done => format!("revoked {}; still to revoke: {left}", output::joined(done)),
                }
            })?;
        }
    }
    if let Removed::Invite(invite) = what
        && !roster.invite_is_spent(&invite)
    {
        output::note(
            "nobody has used an invite with this id, and the fleet cannot tell whether there is one",
        );
    }
    if options.with_approved && !still_work.is_empty() {
        output::warn(format!(
            "it let this device in too, which still works: {}",
            output::joined(&still_work)
        ));
    } else if !still_work.is_empty() {
        output::warn(format!(
            "it let these in, and they still work: {}",
            output::joined(&still_work)
        ));
        output::hint(format!(
            "remove them too with `roost fleet revoke {what} --with-approved` if somebody else \
             may have had it"
        ));
    }
    if app.is_json() {
        output::json(&json!({
            "revoked": what.to_string(),
            "alsoRevoked": also_revoked,
            "stillWork": still_work,
            "accepted": accepted,
            "unreachable": unreachable,
            "refused": refused,
        }))?;
    } else if refused.is_empty() {
        output::line(format!("revoked {} ({what})", options.target))?;
        for key in &also_revoked {
            output::line(format!("revoked {key}"))?;
        }
    } else {
        output::line(format!(
            "only {} of {} nodes that answer took the removal of {} ({what})",
            accepted.len(),
            accepted.len() + refused.len(),
            options.target
        ))?;
    }
    if what == Removed::Node(roster.home()) {
        output::note("that was the home node; choose another with `roost fleet home set NODE`");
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
async fn ask_home(
    client: &Client,
    home: NodeId,
    what: Removed,
    unused: bool,
) -> anyhow::Result<()> {
    let Removed::Key(key) = what else {
        return Err(usage(
            "only the fleet's authority key can do this at once; say with --authority-key FILE \
             where it is, or use `roost node remove` or `roost fleet invite revoke`",
        ));
    };
    let chosen = client.options().node;
    let client = match client.context() {
        Some(_) => &client.at(&NodeRef::Id(chosen.unwrap_or(home))).await?,
        None => client,
    };
    let query = RevokeQuery {
        unused,
        ..RevokeQuery::default()
    };
    (client.call(&ops::KEY_REVOKE, KeyPath { key }, query, NoBody)).await?;
    Ok(())
}

fn key_name(roster: &Roster, key: &SignerId) -> Option<Name> {
    let policy = roster.policy();
    let name = match key {
        SignerId::Device(id) => policy.device(id).map(|(name, _)| name),
        SignerId::Token(id) => policy.token(id).map(|(name, _)| name),
        SignerId::Node(_) => None,
    };
    name.cloned()
}

/// Never guesses: a name that means two things is refused.
fn resolve(roster: &Roster, target: &str, unused: bool) -> anyhow::Result<Removed> {
    if let Ok(key) = target.parse::<SignerId>() {
        let (is_known, what) = match key {
            SignerId::Node(node) => (roster.node(&node).is_some(), Removed::Node(node)),
            key => (
                unused || roster.is_revoked(&key).is_some(),
                Removed::Key(key),
            ),
        };
        // Not all nodes may have heard of an earlier removal.
        if is_known || roster.buried().contains(&what) {
            return Ok(what);
        }
        if let SignerId::Device(_) | SignerId::Token(_) = key {
            output::hint(format!(
                "to take back the approval of a key that nobody has added yet, run `roost fleet \
                 revoke {key} --unused`"
            ));
        }
        return Err(not_found(format!("no node that answers knows {key}")));
    }
    if let Ok(invite) = target.parse::<InviteId>() {
        return Ok(Removed::Invite(invite));
    }
    let policy = roster.policy();
    let named = |name: &Name| name.as_str() == target;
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
            let ids = output::joined(&found);
            Err(usage(format!(
                "{target} is the name of several things; give one of {ids}"
            )))
        }
    }
}
