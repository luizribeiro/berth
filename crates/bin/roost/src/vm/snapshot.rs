use roost_api::{NoBody, OpKind, ProjectQuery, SnapshotVm, VmPath, VmSnapshot, VmSnapshots, ops};
use roost_client::Client;
use roost_types::{HowTaken, Name, VmRef};

use super::Which;
use crate::{
    app::App,
    exit::usage,
    history::print_operation,
    output::{self, Row},
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// List this VM's snapshots and show which are ready to restore.
    List(Which),
    /// Save a snapshot on the VM's node.
    Create(Named),
    /// Replace the VM's disks and EFI variables with the saved copies.
    Restore {
        #[command(flatten)]
        snapshot: Named,
        /// Confirm losing changes made after the snapshot.
        #[arg(long)]
        yes: bool,
    },
    /// Permanently delete one saved snapshot.
    Delete {
        #[command(flatten)]
        snapshot: Named,
        /// Confirm deleting the saved copy.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, clap::Args)]
pub struct Named {
    #[command(flatten)]
    which: Which,
    /// The snapshot's name, unique within this VM.
    name: Name,
    /// Return as soon as the operation is accepted.
    #[arg(long)]
    no_wait: bool,
}

async fn list(client: &Client, which: &Which) -> anyhow::Result<VmSnapshots> {
    let query = ProjectQuery {
        project: which.project.clone(),
    };
    let list = client
        .call(&ops::VM_SNAPSHOT_LIST, which.path(), query, NoBody)
        .await?;
    if let VmRef::Id(id) = which.vm
        && list.vm != id
    {
        anyhow::bail!("the node returned snapshots for a different VM");
    }
    Ok(list)
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let (snapshot, op, kind) = match command {
        Command::List(which) => {
            let list = list(&app.client().await?, &which).await?;
            return if app.is_json() {
                output::json(&list)
            } else {
                output::rows(&list.snapshots)
            };
        }
        Command::Create(snapshot) => (snapshot, &ops::VM_SNAPSHOT_CREATE, OpKind::SnapshotCreate),
        Command::Restore { snapshot, yes } => {
            if !yes {
                return Err(usage(
                    "use --yes to confirm replacing the VM's disks and EFI variables",
                ));
            }
            (snapshot, &ops::VM_SNAPSHOT_RESTORE, OpKind::SnapshotRestore)
        }
        Command::Delete { snapshot, yes } => {
            if !yes {
                return Err(usage(
                    "use --yes to confirm permanently deleting the snapshot",
                ));
            }
            (snapshot, &ops::VM_SNAPSHOT_DELETE, OpKind::SnapshotDelete)
        }
    };
    let client = app.client().await?;
    let current = list(&client, &snapshot.which).await?;
    let writer = client.if_match(&current.resource_version)?;
    let path = VmPath {
        vm: VmRef::Id(current.vm),
    };
    let query = ProjectQuery {
        project: snapshot.which.project,
    };
    let body = SnapshotVm {
        name: snapshot.name,
    };
    let operation = writer.call(op, path, query, body).await?;
    if operation.vm != Some(current.vm) || operation.kind != kind {
        anyhow::bail!("the node did not confirm {kind} for VM {}", current.vm);
    }
    if snapshot.no_wait {
        return print_operation(app, &operation);
    }
    let done = app.finish_operation(&client, &operation).await?;
    if done.id != operation.id
        || done.node != operation.node
        || done.vm != operation.vm
        || done.kind != kind
    {
        anyhow::bail!("the node returned a different operation while waiting for {kind}");
    }
    print_operation(app, &done)
}

impl Row for VmSnapshot {
    const HEADER: &'static [&'static str] =
        &["NAME", "STATE", "TAKEN", "BACKEND", "VIRTUAL GiB", "GUEST"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.name.to_string(),
            if self.ready { "ready" } else { "incomplete" }.to_owned(),
            output::time(self.created_at),
            self.backend.clone(),
            self.size.0.to_string(),
            match self.how {
                HowTaken::Stopped => "stopped",
                HowTaken::PowerCut => "power cut",
                HowTaken::Unknown => "unknown",
            }
            .to_owned(),
        ]
    }
}
