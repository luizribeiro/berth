use std::time::Duration;

use roost_api::{Backup, BackupQuery, BackupVm, NoBody, NoPath, Operation, ProjectQuery, ops};
use roost_client::Client;
use roost_types::{HowTaken, Name};

use crate::{
    app::App,
    history::print_operation,
    output, parse,
    vm::{Which, shutdown},
};

/// Slower than any disk that somebody would keep backups on.
const BYTES_PER_SECOND: u64 = 20 << 20;

#[derive(Debug, clap::Args)]
pub struct Make {
    #[command(flatten)]
    which: Which,
    /// Shut the VM down if it runs, and start it again as soon as its disks have been read.
    #[arg(long)]
    stop: bool,
    /// How long the guest may take to shut down, such as 30s, before its power is pulled. At most
    /// 1h.
    #[arg(long, value_parser = parse::duration, requires = "stop")]
    grace: Option<Duration>,
    /// Which of the directories for backups of the VM's node gets it. Not needed if there is one.
    #[arg(long, value_name = "NAME")]
    to: Option<Name>,
    /// Allow a directory on the same disk as the VM. Both are lost when that disk fails.
    #[arg(long)]
    same_disk: bool,
    /// Return at once.
    #[arg(long)]
    no_wait: bool,
}

/// How long it may take to read or to write this much.
pub fn time_for(bytes: u64) -> Duration {
    Duration::from_secs(bytes / BYTES_PER_SECOND)
}

pub async fn make(app: &App, options: Make) -> anyhow::Result<()> {
    let Make {
        which,
        stop,
        grace,
        to,
        same_disk,
        no_wait,
    } = options;
    let client = app.client().await?;
    let seconds = |grace: Duration| u32::try_from(grace.as_secs());
    let body = BackupVm {
        root: to,
        stop,
        graceful_seconds: grace.map(seconds).transpose()?,
        same_disk,
    };
    let query = ProjectQuery {
        project: which.project.clone(),
    };
    let operation = client.call(&ops::VM_BACKUP, which.path(), query, body);
    let operation = operation.await?;
    if no_wait {
        return print_operation(app, &operation);
    }
    // Whoever may back a VM up may perhaps not look at it.
    let vm = which.get(&client).await.ok();
    let disks = vm.iter().flat_map(|vm| vm.spec.disks.values());
    let gib: u64 = disks.filter_map(|disk| disk.size).map(|size| size.0).sum();
    let guest = if stop {
        shutdown(app, &which, grace).await?
    } else {
        Duration::ZERO
    };
    let more = guest + time_for(gib << 30);
    let done = app.finish_operation_within(&client, &operation, more);
    let done = done.await?;
    match made(&client, &done).await {
        Some(backup) => print(app, &backup),
        None => print_operation(app, &done),
    }
}

/// `None` if the caller may not look at backups.
async fn made(client: &Client, operation: &Operation) -> Option<Backup> {
    let query = BackupQuery {
        project: None,
        vm: operation.vm,
        local: false,
    };
    let list = client.call(&ops::BACKUP_LIST, NoPath {}, query, NoBody);
    let list = list.await.ok()?;
    let mut items = list.items.into_iter();
    items.find(|backup| Some(backup.id) == operation.backup)
}

fn print(app: &App, backup: &Backup) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(backup);
    }
    let size: u64 = backup.disks.values().sum();
    let mut lines = vec![
        ("backup", backup.id.to_string()),
        ("vm", output::maybe(backup.vm_name.as_ref())),
        ("taken", output::time(backup.taken_at)),
        ("place", backup.root.to_string()),
        ("disks", output::bytes(size)),
        ("new", output::bytes(backup.bytes)),
        ("kept until", output::time(backup.stays_until)),
    ];
    if backup.how == HowTaken::PowerCut {
        let why = "the guest did not shut down in time, so its disks are as after a power failure";
        lines.push(("state", why.to_owned()));
    }
    output::fields(&lines)
}
