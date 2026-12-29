//! Backups, and the keys that open them.

mod choose;
mod directory;
mod key;
mod make;
mod opened;
mod restore;

use std::sync::Arc;

use roost_api::{
    Backup, BackupKey, BackupKeySpec, BackupPath, BackupQuery, List, ListQuery, NamePath, NoBody,
    NoPath, NoQuery, PutRequest, ops,
};
use roost_auth::NodeRef;
use roost_client::Client;
use roost_fleet_core::Roster;
use roost_types::{BackupId, HowTaken, Name, NodeId, VmRef};
use serde_json::json;

use crate::{
    app::App,
    exit::{not_found, usage},
    object::{self, DeleteOptions, Kind, Write},
    output::{self, Row},
};

pub use make::{Make, make};
#[cfg(test)]
pub use restore::binding as restore_binding;
pub use restore::{Restore, restore};

const KEYS: Kind<BackupKey> = Kind::new("backup key");

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Make the key that opens your backups. There are no backups without one.
    ///
    /// Do this on your own machine. It shows the key once, for you to keep, and gives the fleet only
    /// the half that encrypts. Nobody can restore a backup without the key.
    Init(Init),
    /// Print what the recovery sheet says about the fleet, without the key. Do it when a node has
    /// joined.
    Sheet,
    /// Print the disk recovery script built into this client. No fleet, backup or key is needed.
    ///
    /// Save a copy with the recovery sheet, away from the backups. Check its SHA-256 against
    /// the sheet before use. Never run a script from the backup directory.
    Helper,
    /// List the backups that you may see.
    List {
        /// Only those of this VM, by its name or id. The VM need not exist any more.
        vm: Option<VmRef>,
        /// Only those of VMs in this project.
        #[arg(long)]
        project: Option<Name>,
    },
    /// Show what is in a backup, or in a directory with backups that no fleet knows.
    ///
    /// The key is used on this machine only, and nothing is restored.
    Open(directory::Open),
    /// Delete a backup. A node allows it only when the backup is old enough.
    Delete {
        backup: BackupId,
        /// The node that has it, if there is more than one.
        #[arg(long, value_name = "NODE")]
        on: Option<NodeRef>,
    },
    /// Manage the keys that open backups.
    #[command(subcommand)]
    Key(KeyCommand),
}

#[derive(Debug, clap::Args)]
pub struct Init {
    /// What the fleet calls the key.
    #[arg(default_value = "recovery")]
    name: Name,
    /// Let the key open only the backups of this project.
    #[arg(long)]
    project: Option<Name>,
    /// Put the new key in the place of one with this name. Backups from before still open with the
    /// old key and with no other, so keep that one, or delete them if somebody else has it.
    #[arg(long)]
    replace: bool,
    #[command(flatten)]
    new: key::NewKey,
}

#[derive(Debug, clap::Subcommand)]
pub enum KeyCommand {
    /// Make a key for somebody else to open backups with, on that person's own machine.
    ///
    /// It needs no fleet. An administrator adds the public half, which it prints at the end, with
    /// `roost backup key set`.
    New(key::NewKey),
    /// List the keys that open the backups of today.
    List,
    /// Show the public half of a key.
    Show { name: Name },
    /// Add a key that exists already, or change one.
    Set {
        name: Name,
        /// The public half, which begins with age1pq1.
        #[arg(long, conflicts_with = "key")]
        recipient: Option<String>,
        /// Only its public half leaves this machine.
        #[command(flatten)]
        key: key::KeyOption,
        /// Let the key open only the backups of this project.
        #[arg(long)]
        project: Option<Name>,
        #[command(flatten)]
        write: Write,
    },
    /// Make no more backups that this key opens. It still opens those that there are.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::{bind, local, under};
    let [list_keys, show_key, set_key, delete_key] = KEYS.bindings();
    let init = set_key.clone().named("init").needs(&ops::ROSTER_GET);
    let new_key = local("new", "makes a key that no node hears of");
    let keys = [list_keys, show_key, set_key, delete_key, new_key];
    let mut bindings = vec![
        init,
        bind("sheet", &ops::ROSTER_GET),
        local("helper", "prints a program that is part of this one"),
        bind("list", &ops::BACKUP_LIST).needs(&ops::ROSTER_GET),
        directory::binding(),
        bind("delete", &ops::BACKUP_DELETE).needs(&ops::BACKUP_LIST),
    ];
    bindings.extend(under("key", keys));
    bindings
}

impl Row for BackupKey {
    const HEADER: &'static [&'static str] = &["NAME", "OPENS", "PUBLIC HALF"];

    fn cells(&self) -> Vec<String> {
        let project = self.spec.project.as_ref();
        let opens = project.map(|project| format!("the project {project}"));
        // Enough to tell two apart. All of it would be 25 lines long.
        let shown: String = self.spec.recipient.chars().take(20).collect();
        vec![
            self.metadata.name.to_string(),
            opens.unwrap_or_else(|| "everything".to_owned()),
            format!("{shown}…"),
        ]
    }
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Init(options) => init(app, options).await,
        Command::Sheet => {
            let roster = app.client().await?.roster().await?;
            let sheet = key::Sheet {
                name: None,
                project: None,
                roster: Some(&*roster),
            };
            output::raw(sheet.text(None).as_bytes())
        }
        Command::List { vm, project } => list(app, vm, project).await,
        Command::Helper => output::raw(roost_backup_core::SCRIPT.as_bytes()),
        Command::Open(options) => directory::open(app, options).await,
        Command::Delete { backup, on } => delete(app, backup, on).await,
        Command::Key(command) => key(app, command).await,
    }
}

async fn init(app: &App, options: Init) -> anyhow::Result<()> {
    let Init {
        name,
        project,
        replace,
        new,
    } = options;
    let client = app.client().await?;
    let path = NamePath { name: name.clone() };
    let current = object::optional(KEYS.get(&client, path.clone(), None).await)?;
    if current.is_some() && !replace {
        return Err(usage(format!(
            "there already is a key {name}, and only it opens the backups that it is for; name \
             another one, or say --replace"
        )));
    }
    if matches!(app.selection()?, roost_client::Selection::Socket(_)) {
        output::warn(
            "this machine is a node of the fleet, and the key is about to be made on it; a machine \
             that keeps no backups and runs no VMs is a better place, once `roost login` has given \
             it access",
        );
    }
    let roster = client.roster().await?;
    let sheet = key::Sheet {
        name: Some(&name),
        project: project.as_ref(),
        roster: Some(&*roster),
    };
    let key = new.make(app, &sheet)?;
    let body = PutRequest {
        labels: current
            .as_ref()
            .map(|current| current.metadata.labels.clone())
            .unwrap_or_default(),
        spec: BackupKeySpec {
            recipient: key.recipient(),
            project,
        },
    };
    let write = Write::default();
    let applied = KEYS.store(&client, path, None, &write, current.as_ref(), body);
    let applied = applied.await.map_err(|error| {
        anyhow::Error::from(error).context(format!(
            "the fleet may not have the key yet; keep the sheet, and repeat this with `roost backup \
             key set {name}`, which asks for the key"
        ))
    })?;
    object::report(
        app,
        KEYS.name,
        name.as_str(),
        current.as_ref(),
        &applied,
        &write,
    )?;
    output::explain(
        "\nBackups that are made from now on open with this key. `roost vm backup VM --stop` makes \
         one. Roost makes none by itself.",
    );
    Ok(())
}

async fn key(app: &App, command: KeyCommand) -> anyhow::Result<()> {
    match command {
        KeyCommand::New(new) => {
            let sheet = key::Sheet {
                name: None,
                project: None,
                roster: None,
            };
            let recipient = new.make(app, &sheet)?.recipient();
            if app.is_json() {
                return output::json(&json!({ "recipient": recipient }));
            }
            output::explain("\nThe public half, which is no secret:");
            output::line(recipient)
        }
        KeyCommand::List => KEYS.list(app, ListQuery::default()).await,
        KeyCommand::Show { name } => KEYS.show(app, NamePath { name }, None).await,
        KeyCommand::Set {
            name,
            recipient,
            key,
            project,
            write,
        } => {
            let edit = |current: Option<BackupKeySpec>| {
                let recipient = match (recipient, current.as_ref()) {
                    (Some(recipient), _) => recipient.trim().to_owned(),
                    (None, Some(current)) if !key.is_given() => current.recipient.clone(),
                    (None, _) => key.read()?.recipient(),
                };
                Ok(BackupKeySpec {
                    recipient,
                    project: project.or(current.and_then(|current| current.project)),
                })
            };
            (KEYS.change(app, NamePath { name }, None, &write, edit)).await
        }
        KeyCommand::Delete { name, options } => {
            KEYS.delete(app, NamePath { name }, None, &options).await
        }
    }
}

/// A backup with what the fleet calls its nodes.
struct Shown<'a> {
    backup: &'a Backup,
    roster: Option<&'a Roster>,
}

impl Row for Shown<'_> {
    const HEADER: &'static [&'static str] = &[
        "TAKEN",
        "VM",
        "PROJECT",
        "PLACE",
        "NEW",
        "KEPT UNTIL",
        "STATE",
        "ID",
    ];

    fn cells(&self) -> Vec<String> {
        let backup = self.backup;
        let vm = backup.vm_name.as_ref().map(Name::to_string);
        let place = format!("{}/{}", node_name(self.roster, backup.node), backup.root);
        vec![
            output::time(backup.taken_at),
            vm.unwrap_or_else(|| backup.vm.to_string()),
            output::maybe(backup.project.as_ref()),
            place,
            output::bytes(backup.bytes),
            output::time(backup.stays_until),
            state(backup),
            backup.id.to_string(),
        ]
    }
}

fn state(backup: &Backup) -> String {
    let doubt = backup.origin.doubt().map(str::to_owned);
    let problem = backup.problem.clone().or(doubt);
    problem.unwrap_or_else(|| match backup.how {
        HowTaken::PowerCut => "as after a power failure".to_owned(),
        HowTaken::Stopped | HowTaken::Unknown => "good".to_owned(),
    })
}

/// The name of a node, or its id if it has left.
fn node_name(roster: Option<&Roster>, node: NodeId) -> String {
    let known = roster.and_then(|roster| roster.node(&node));
    known.map_or_else(|| node.to_string(), |node| node.name.to_string())
}

fn node_id(roster: &Roster, node: &NodeRef) -> anyhow::Result<NodeId> {
    let name = match node {
        NodeRef::Id(id) => return Ok(*id),
        NodeRef::Name(name) => name,
    };
    let mut nodes = roster.nodes();
    let found = nodes.find(|known| known.name == *name);
    found
        .map(|node| node.id)
        .ok_or_else(|| not_found(format!("there is no node {name}")))
}

/// Every backup that the caller may see, and says which nodes did not answer.
async fn all(client: &Client, query: BackupQuery) -> anyhow::Result<List<Backup>> {
    Ok((client.call(&ops::BACKUP_LIST, NoPath {}, query, NoBody)).await?)
}

async fn list(app: &App, vm: Option<VmRef>, project: Option<Name>) -> anyhow::Result<()> {
    let client = app.client().await?;
    let query = BackupQuery {
        project,
        vm: match &vm {
            Some(VmRef::Id(id)) => Some(*id),
            _ => None,
        },
        local: false,
    };
    let mut list = all(&client, query).await?;
    let nameless = list.items.iter().filter(|backup| backup.vm_name.is_none());
    let nameless = nameless.count();
    if let Some(VmRef::Name(name)) = &vm {
        list.items
            .retain(|backup| backup.vm_name.as_ref() == Some(name));
        if nameless > 0 {
            output::note(format!(
                "{nameless} more are of VMs whose names their nodes do not know; `roost backup list` \
                 has them, and `roost backup open ID` says what is in one"
            ));
        }
    }
    if app.is_json() {
        output::unreachable(&list.unreachable);
        return output::json(&list);
    }
    output::unreachable(&list.unreachable);
    let roster: Option<Arc<Roster>> = client.roster().await.ok();
    let shown: Vec<_> = (list.items.iter())
        .map(|backup| Shown {
            backup,
            roster: roster.as_deref(),
        })
        .collect();
    output::rows(&shown)
}

async fn delete(app: &App, id: BackupId, on: Option<NodeRef>) -> anyhow::Result<()> {
    let client = app.client().await?;
    let node = match on {
        Some(node) => node,
        None => {
            let list = all(&client, BackupQuery::default()).await?;
            let found = list.items.iter().find(|backup| backup.id == id);
            let Some(found) = found else {
                output::unreachable(&list.unreachable);
                return Err(not_found(format!("there is no backup {id}")));
            };
            NodeRef::Id(found.node)
        }
    };
    let path = BackupPath { node, backup: id };
    client
        .call(&ops::BACKUP_DELETE, path, NoQuery {}, NoBody)
        .await?;
    object::deleted(app, "backup", &id.to_string(), false)
}
