use std::{io::IsTerminal, time::Duration};

use anyhow::{Context as _, bail};
use berth_api::{AppendChange, RosterHead, UnreachableNode};
use berth_auth::{NodeRef, PolicyKind, Signed, SoftwareKey};
use berth_fleet_core::{
    ChainStore, Change, Followed, Removed, Roster, RosterOp, Tombstone, follow,
};
use berth_types::{Name, NodeId};
use serde::Serialize;

use super::{Refusal, refusals, silent, survey};
use crate::{
    app::App,
    exit::{not_found, usage},
    keys::AuthorityOption,
    output, parse,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Make another node the home, also when the old one is lost or stolen.
    Set(Set),
}

#[derive(Debug, clap::Args)]
pub struct Set {
    node: NodeRef,
    /// The number of the last change that you trust. Later changes are dropped, for a home node
    /// that somebody else had in their hands. Without this every change is kept that a node which
    /// answers knows.
    #[arg(long, value_name = "NUMBER")]
    after: Option<u64>,
    /// Drop the changes without asking.
    #[arg(long)]
    yes: bool,
    /// Let devices, tokens and nodes back in whose removal is among the dropped changes, or was
    /// signed by an authority that is. What a remaining authority has removed stays removed.
    #[arg(long, requires = "after")]
    forget_removals: bool,
    #[command(flatten)]
    authority: AuthorityOption,
    /// Show what would happen, and change nothing.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Moved {
    home: NodeId,
    name: Name,
    dropped: Vec<Dropped>,
    /// Removals that are in no change. An authority signed them that is dropped too.
    orphaned: Vec<Orphaned>,
    /// Absent in a dry run.
    head: Option<RosterHead>,
    /// The nodes that nobody could ask for changes.
    unreachable: Vec<UnreachableNode>,
    refused: Vec<Refusal>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dropped {
    seq: u64,
    at: String,
    what: String,
    /// Whether it removed something that stays removed.
    removal_kept: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Orphaned {
    removed: String,
    removal_kept: bool,
}

/// What an authority has to sign. The removals have to be known before the changes that they were
/// in disappear, so they go first.
struct Plan {
    dropped: Vec<Change>,
    orphaned: Vec<Removed>,
    /// Projects that are gone with the changes.
    lost_projects: Vec<Name>,
    tombstones: Vec<AppendChange>,
    transfer: Signed<Change>,
    /// The fleet once all of this has happened.
    after: Roster,
}

pub async fn set(app: &App, options: Set) -> anyhow::Result<()> {
    let client = app.client().await?;
    let survey = survey(&client).await?;
    let roster = survey.chain.roster();
    let node = find(roster, &options.node)?;
    let name = roster.node(&node).map(|node| node.name.clone());
    let name = name.context("the node is gone")?;
    let key = options.authority.load(&app.contexts, roster)?;
    let unreachable = silent(&survey);
    if let Some(silent) = unreachable.iter().find(|silent| silent.id == node) {
        bail!(
            "{name} does not answer, so it cannot become the home: {}",
            silent.reason
        );
    }
    let plan = plan(
        &survey.chain,
        &key,
        node,
        options.after,
        options.forget_removals,
    )?;

    let dropped: Vec<_> = (plan.dropped.iter())
        .map(|change| Dropped {
            seq: change.seq,
            at: output::time(change.at),
            what: describe(&change.op),
            removal_kept: (change.op.removal())
                .is_some_and(|removal| plan.after.is_removed(&removal)),
        })
        .collect();
    let orphaned: Vec<_> = (plan.orphaned.iter())
        .map(|removed| Orphaned {
            removed: removed.to_string(),
            removal_kept: plan.after.is_removed(removed),
        })
        .collect();
    if !app.is_json() || !dropped.is_empty() {
        announce(&name, &dropped, &orphaned);
    }
    if !plan.lost_projects.is_empty() {
        let lost: Vec<_> = plan.lost_projects.iter().map(Name::as_str).collect();
        output::warn(format!(
            "these projects are gone with the changes: {}; one that is made again under the same \
             name is another project, and only administrators reach the VMs and volumes of the \
             first (`berth vm clone` brings a VM into the new one)",
            lost.join(", ")
        ));
    }
    for node in &unreachable {
        output::warn(format!(
            "{} did not answer ({}); a change that only it knows is lost",
            node.name, node.reason
        ));
    }
    let mut head = None;
    let mut refused = Vec::new();
    if !options.dry_run {
        if !dropped.is_empty() && !options.yes && !confirmed()? {
            return Err(usage(
                "nothing was changed; say --yes to drop these changes",
            ));
        }
        let mut records = plan.tombstones;
        records.push(AppendChange::Change(plan.transfer.clone()));
        refused = refusals(&survey, &client.tell(&survey, None, &records).await?);
        let settled = (client.settled(node, &plan.transfer, app.patience(Duration::ZERO))).await;
        let chain = settled.with_context(|| {
            format!(
                "{name} does not say yet that it is the home; see `berth --via {name} fleet status`"
            )
        })?;
        let (epoch, seq, digest) = chain.roster().head();
        head = Some(RosterHead {
            epoch,
            seq,
            head: digest,
        });
        if let Some(context) = client.context() {
            app.contexts.refresh(&context.name, chain.roster())?;
        }
    }
    let moved = Moved {
        home: node,
        name,
        dropped,
        orphaned,
        head,
        unreachable,
        refused,
    };
    if app.is_json() {
        return output::json(&moved);
    }
    let done = if options.dry_run {
        "would become"
    } else {
        "is"
    };
    output::line(format!("{} {done} the home node", moved.name))
}

fn find(roster: &Roster, node: &NodeRef) -> anyhow::Result<NodeId> {
    let found = roster.nodes().find(|known| match node {
        NodeRef::Id(id) => known.id == *id,
        NodeRef::Name(name) => known.name == *name,
    });
    let missing = || not_found(format!("the fleet has no node {node}"));
    Ok(found.ok_or_else(missing)?.id)
}

fn plan(
    chain: &ChainStore,
    key: &SoftwareKey,
    node: NodeId,
    after: Option<u64>,
    forget_removals: bool,
) -> anyhow::Result<Plan> {
    let (_, seq, _) = chain.roster().head();
    let last_good = after.unwrap_or(seq);
    if last_good > seq {
        return Err(usage(format!("the last change has the number {seq}")));
    }
    let dropped = (chain.after(last_good).iter())
        .map(Signed::peek_unverified)
        .collect::<Result<Vec<_>, _>>()?;
    let removals = dropped.iter().filter_map(|change| change.op.removal());
    let removals: Vec<_> = removals.filter(|_| !forget_removals).collect();
    let at = parse::now();
    let mut after_burial = chain.clone();
    let mut tombstones = Vec::new();
    let mut bury = |chain: &mut ChainStore, what: Removed| -> anyhow::Result<()> {
        let tombstone = Tombstone {
            fleet: chain.roster().fleet_id(),
            what,
            at,
        };
        let tombstone = Signed::sign(&tombstone, key)?;
        // Only new ones have to be told to anybody.
        if chain.bury(tombstone.clone())? {
            tombstones.push(AppendChange::Tombstone(tombstone));
        }
        Ok(())
    };
    for what in &removals {
        bury(&mut after_burial, *what)?;
    }
    let transfer = Signed::sign(&chain.transfer_home(node, last_good, at), key)?;
    let mut followed = follow_as_a_node(&after_burial, &transfer)?;
    let mut orphaned = followed.forgotten.clone();
    if !forget_removals {
        // Their authorities are gone with the dropped changes, so they need the word of this one.
        for what in &orphaned {
            bury(&mut after_burial, *what)?;
        }
        followed = follow_as_a_node(&after_burial, &transfer)?;
        if let Some(what) = followed.forgotten.first() {
            bail!("the fleet would forget that {what} was removed");
        }
    }
    orphaned.retain(|what| !(dropped.iter()).any(|change| change.op.removal() == Some(*what)));
    let before = chain.roster().policy();
    let after = followed.chain.roster().clone();
    let is_lost = |name: &&Name| {
        let project = before.unique(PolicyKind::Project, name);
        project.is_some_and(|project| !after.policy().has(PolicyKind::Project, &project))
    };
    Ok(Plan {
        dropped,
        orphaned,
        lost_projects: before.projects.keys().filter(is_lost).cloned().collect(),
        tombstones,
        transfer,
        after,
    })
}

/// Before anything irrevocable is sent.
fn follow_as_a_node(chain: &ChainStore, transfer: &Signed<Change>) -> anyhow::Result<Followed> {
    let refused = "the fleet would not accept this";
    let followed = follow(chain, std::slice::from_ref(transfer)).context(refused)?;
    match followed.stopped {
        Some(error) => Err(error).context(refused),
        None => Ok(followed),
    }
}

fn announce(name: &Name, dropped: &[Dropped], orphaned: &[Orphaned]) {
    if dropped.is_empty() {
        output::note(format!(
            "{name} becomes the home node, and every known change is kept"
        ));
        return;
    }
    output::note(format!(
        "{name} becomes the home node, and these changes are dropped:"
    ));
    for change in dropped {
        let kept = if change.removal_kept {
            " (stays in force)"
        } else {
            ""
        };
        output::note(format!(
            "  {}  {}  {}{kept}",
            change.seq, change.at, change.what
        ));
    }
    for removal in orphaned {
        let fate = if removal.removal_kept {
            "stays in force"
        } else {
            "is undone"
        };
        output::note(format!(
            "  the removal of {} by an authority that these changes added ({fate})",
            removal.removed
        ));
    }
}

fn confirmed() -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    eprint!("Type yes to go on: ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == "yes")
}

fn describe(op: &RosterOp) -> String {
    match op {
        RosterOp::AddAuthority { name, .. } => format!("add the authority {name}"),
        RosterOp::RemoveAuthority { key } => format!("remove the authority {key}"),
        RosterOp::TransferHome { node } => format!("make {node} the home"),
        RosterOp::AddNode { record, .. } => format!("add the node {} {}", record.name, record.id),
        RosterOp::AddKey { key, .. } => {
            format!("add {} {} of {}", key.name, key.id(), key.owner.user())
        }
        RosterOp::RemoveNode { node } => format!("remove the node {node}"),
        RosterOp::RevokeKey { id } => format!("revoke {id}"),
        RosterOp::RevokeInvite { id } => format!("revoke the invite {id}"),
        RosterOp::SetNode { name, .. } => format!("change the node {name}"),
        RosterOp::SetRelay { relay, .. } => format!("set the relay {}", relay.name),
        RosterOp::DropRelay { name } => format!("remove the relay {name}"),
        RosterOp::PutPolicy(object) => format!("set the {} {}", object.kind, object.name),
        RosterOp::DeletePolicy { kind, name } => format!("delete the {kind} {name}"),
        RosterOp::PutPassive(object) => format!("set the {} {}", object.kind, object.name),
        RosterOp::DropPassive { kind, name } => format!("delete the {kind} {name}"),
    }
}
