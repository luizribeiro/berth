use std::path::PathBuf;

use anyhow::bail;
use roost_api::AppendChange;
use roost_auth::{PublicKey, Signer as _, SoftwareKey};
use roost_client::Client;
use roost_fleet_core::{Assurance, ChainStore, RosterOp};
use roost_types::Name;
use serde_json::json;

use super::{Decided, decide, next_change, survey};
use crate::{
    access::Protection,
    app::App,
    exit::{failed, not_found, usage},
    keys::{self, AuthorityOption},
    output,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Add an authority, so that losing one key does not lose the fleet.
    Add(Add),
    /// Stop trusting an authority. What it removed stays removed.
    Remove(Remove),
}

#[derive(Debug, clap::Args)]
pub struct Add {
    name: Name,
    /// Make a key and write it here.
    #[arg(long, value_name = "FILE", required_unless_present = "public_key")]
    key_file: Option<PathBuf>,
    /// Use a key that you made elsewhere, such as in a hardware token.
    #[arg(long, value_name = "KEY", conflicts_with = "key_file")]
    public_key: Option<PublicKey>,
    /// How well the private key is protected.
    #[arg(long, value_enum, default_value_t = Protection::Software)]
    assurance: Protection,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Debug, clap::Args)]
pub struct Remove {
    /// The name of the authority, or its public key.
    authority: String,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Debug, clap::Args)]
struct Signing {
    #[command(flatten)]
    authority: AuthorityOption,
    /// Print the signed change for a Nix configuration, and change nothing in the fleet.
    #[arg(long)]
    print: bool,
}

#[cfg(test)]
pub fn bindings() -> [crate::bindings::Binding; 2] {
    use roost_api::ops::{ROSTER_APPEND, ROSTER_GET};

    use crate::bindings::bind;
    [
        bind("add", &ROSTER_APPEND).needs(&ROSTER_GET),
        bind("remove", &ROSTER_APPEND).needs(&ROSTER_GET),
    ]
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let client = app.client().await?;
    match command {
        Command::Add(options) => add(app, &client, options).await,
        Command::Remove(options) => remove(app, &client, options).await,
    }
}

async fn add(app: &App, client: &Client, options: Add) -> anyhow::Result<()> {
    let chain = survey(client).await?.chain;
    let signer = options
        .signing
        .authority
        .load(&app.contexts, chain.roster())?;
    let taken = (chain.roster().authorities().values()).any(|known| known.name == options.name);
    if taken {
        bail!("there already is an authority named {}", options.name);
    }
    let key = match (options.public_key, &options.key_file) {
        (Some(key), _) => key,
        (None, Some(file)) => keys::make_or_load(file)?.0.public(),
        (None, None) => return Err(usage("either --key-file or --public-key")),
    };
    let op = RosterOp::AddAuthority {
        key,
        name: options.name.clone(),
        assurance: options.assurance.into(),
    };
    if options.signing.print {
        let change = next_change(&chain, &signer, op)?;
        return output::json(&AppendChange::Change(change));
    }
    let decided = decide(client, &signer, &op).await?;
    if Assurance::from(options.assurance) == Assurance::Software
        && let Some(file) = options.key_file
    {
        output::note(format!("move the new key offline now: {}", file.display()));
    }
    print(app, "added", &options.name, key, &decided)
}

async fn remove(app: &App, client: &Client, options: Remove) -> anyhow::Result<()> {
    let chain = survey(client).await?.chain;
    let known = chain.roster().authorities();
    let found = known.iter().find(|(key, authority)| {
        authority.name.as_str() == options.authority || key.to_string() == options.authority
    });
    let Some((&key, authority)) = found else {
        let missing = format!("the fleet has no authority {}", options.authority);
        return Err(not_found(missing));
    };
    let name = authority.name.clone();
    let signer = options
        .signing
        .authority
        .load(&app.contexts, chain.roster())?;
    let op = RosterOp::RemoveAuthority { key };
    if options.signing.print {
        let change = next_change(&chain, &signer, op)?;
        return output::json(&AppendChange::Change(change));
    }
    keep_removals(client, &chain, &signer).await?;
    let decided = decide(client, &signer, &op).await?;
    print(app, "removed", &name, key, &decided)
}

/// Takes into the chain what was removed next to it. A node that hears of a removal only after its
/// authority is gone would not believe it any more.
async fn keep_removals(
    client: &Client,
    chain: &ChainStore,
    signer: &SoftwareKey,
) -> anyhow::Result<()> {
    for op in chain.roster().pending_burials() {
        decide(client, signer, &op).await?;
    }
    Ok(())
}

fn print(
    app: &App,
    done: &str,
    name: &Name,
    key: PublicKey,
    decided: &Decided,
) -> anyhow::Result<()> {
    let (accepted, refused) = (&decided.accepted, &decided.refused);
    if app.is_json() {
        let authority = json!({ "name": name, "key": key });
        output::json(&json!({
            done: authority,
            "head": decided.head,
            "accepted": accepted,
            "unreachable": decided.unreachable,
            "refused": refused,
        }))?;
    } else if refused.is_empty() {
        output::line(format!("{done} the authority {name} ({key})"))?;
    } else {
        output::line(format!(
            "only {} of {} nodes that answer {done} the authority {name} ({key})",
            accepted.len(),
            accepted.len() + refused.len(),
        ))?;
    }
    // The one that took it can be the stolen one, which keeps it to itself.
    if !refused.is_empty() {
        return Err(failed());
    }
    Ok(())
}
