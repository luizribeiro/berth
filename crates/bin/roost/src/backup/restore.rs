use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    io::Write as _,
    time::Duration,
};

use anyhow::bail;
use clap::builder::{PossibleValuesParser, TypedValueParser};
use roost_age::Key;
use roost_api::{
    Backup, BackupPath, BackupQuery, NoQuery, ProjectQuery, RestoreBackup, RestoreVm, Vm, VmPath,
    ops,
};
use roost_auth::NodeRef;
use roost_caps::BackendId;
use roost_client::Client;
use roost_fleet_core::Roster;
use roost_spec::{DiskSource, DiskSpec, NicSpec, PlacementTarget, VmPhase, VmSpec};
use roost_types::{BackupId, GiB, HowTaken, MiB, Name, NetworkName, UnixMillis, VmId, VmRef};

use super::{
    all,
    choose::{Wish, choose, moment},
    key::KeyOption,
    make::time_for,
    node_id, node_name,
    opened::Opened,
};
use crate::{
    app::App,
    exit::{NotFound, usage},
    history::print_operation,
    output, parse, terminal,
    vm::{self, Switch, Which},
};

#[derive(Debug, clap::Args)]
pub struct Restore {
    /// The VM whose backup it is. It need not exist any more.
    #[command(flatten)]
    which: Which,
    /// Make another VM of this name with the disks of the backup, and leave the one that they are
    /// from as it is.
    #[arg(long = "as", value_name = "NAME", conflicts_with = "over")]
    new_name: Option<Name>,
    /// Put the disks into the VM itself, which has to be stopped. The disks that it has become
    /// volumes.
    #[arg(long)]
    over: bool,
    /// The newest backup from before this: a day, a time such as 2027-01-31T12:00:00Z, or 2d for two
    /// days ago. Without it the newest one of all.
    #[arg(long, value_name = "TIME", value_parser = moment)]
    at: Option<UnixMillis>,
    /// This backup and no other. `roost backup list` shows the ids.
    #[arg(long, value_name = "ID", conflicts_with = "at")]
    backup: Option<BackupId>,
    /// Restore on this node. The directory with the backup has to be one of its `backupRoots`.
    #[arg(long, value_name = "NODE", conflicts_with = "over")]
    on: Option<NodeRef>,
    /// Only a backup that this node made.
    #[arg(long, value_name = "NODE")]
    from_node: Option<NodeRef>,
    #[command(flatten)]
    changes: Changes,
    #[command(flatten)]
    key: KeyOption,
    /// Restore also what no node of the fleet made while it was in it. Compare the node with your
    /// recovery sheet before.
    #[arg(long)]
    force: bool,
    /// Do not ask before the disks of the VM are replaced.
    #[arg(long, requires = "over")]
    yes: bool,
    /// Return at once.
    #[arg(long)]
    no_wait: bool,
}

/// What is different in the new VM.
#[derive(Debug, clap::Args)]
#[command(next_help_heading = "Options for a new VM")]
struct Changes {
    /// The project of the new VM. That of the old one when absent.
    #[arg(long, conflicts_with = "over")]
    to_project: Option<Name>,
    /// Require this backend for the new VM. The backup's requirements and EFI format must match.
    #[arg(long, requires = "new_name", conflicts_with = "over", value_parser = restore_backend())]
    backend: Option<BackendId>,
    /// Put all disks into this storage pool.
    #[arg(long, value_name = "POOL", conflicts_with = "over")]
    storage: Option<Name>,
    #[arg(long, conflicts_with = "over")]
    cpus: Option<u16>,
    /// For example 512M or 2G.
    #[arg(long, value_parser = parse::memory, conflicts_with = "over")]
    memory: Option<MiB>,
    /// Another network instead of all that the VM had, or `none` for a look at it alone.
    #[arg(long, conflicts_with = "over")]
    network: Option<NetworkName>,
    /// Whether the guest gets Roost's agent if it has none. As in the old VM when absent.
    #[arg(long, value_enum, conflicts_with = "over")]
    agent: Option<Switch>,
}

fn restore_backend() -> impl TypedValueParser<Value = BackendId> {
    // `just schema` writes the file.
    let systems: BTreeMap<&str, BTreeSet<&str>> =
        serde_json::from_str(include_str!("../../backends.json")).expect("the file is valid");
    let backends: BTreeSet<_> = systems.into_values().flatten().collect();
    PossibleValuesParser::new(backends).try_map(|key| key.parse())
}

pub async fn restore(app: &App, options: Restore) -> anyhow::Result<()> {
    if options.new_name.is_none() && !options.over {
        return Err(usage(
            "say with --as what the new VM is called, or with --over that the disks of the VM itself \
             are replaced",
        ));
    }
    let client = app.client().await?;
    let target = match options.over {
        true => Some(stopped(&client, &options.which).await?),
        false => None,
    };
    let roster = client.roster().await?;
    let node = |node: &Option<NodeRef>| {
        let id = node.as_ref().map(|node| node_id(&roster, node));
        id.transpose()
    };
    let mut wish = Wish {
        vm: Some(options.which.vm.clone()),
        at: options.at,
        backup: options.backup,
        made_by: node(&options.from_node)?,
        on: node(&options.on)?,
    };
    if let Some(vm) = &target {
        wish.vm = Some(VmRef::Id(vm.metadata.id.parse()?));
        wish.on = Some(vm.status.node.id);
    }
    let list = all(&client, BackupQuery::default()).await?;
    output::unreachable(&list.unreachable);
    let mut items = list.items;
    if let Some(project) = &options.which.project {
        items.retain(|backup| (backup.project.as_ref()).is_none_or(|own| own == project));
    }
    let mut key = None;
    let backup = match choose(&items, &wish, Some(&roster)) {
        Err(error) if error.is::<NotFound>() && may_have_name(&items, &wish) => {
            let key = key.insert(options.key.read()?);
            learn_names(&client, &roster, &mut items, key).await;
            choose(&items, &wish, Some(&roster))?
        }
        found => found?,
    };
    if let Some(problem) = &backup.problem {
        if backup.vm_name.is_none()
            && wish.backup.is_none()
            && matches!(wish.vm, Some(VmRef::Name(_)))
        {
            bail!(
                "a newer backup of this VM appears damaged. Use --backup to choose a specific backup"
            );
        }
        bail!("this backup cannot be restored: {problem}");
    }
    if let Some(doubt) = backup.origin.doubt().filter(|_| !options.force) {
        return Err(usage(format!(
            "{doubt}, so anybody who can write to the disk may have put this backup there; compare \
             the node {} with your recovery sheet, and then use --force",
            backup.made_by
        )));
    }
    let key = key.map_or_else(|| options.key.read(), Ok)?;
    let opened = Opened::open(&client, &roster, &backup, &key).await?;
    drop(key);
    // An id from a list does not vouch for the name or project shown next to it.
    match &options.which.vm {
        VmRef::Name(name) if *name != opened.vm.name => {
            return Err(usage(format!(
                "this is a backup of {}, and not of {name}; for a renamed VM, use its id {}",
                opened.vm.name, opened.manifest.vm
            )));
        }
        VmRef::Id(id) if *id != opened.manifest.vm => {
            return Err(usage("the backup is of another VM"));
        }
        _ => {}
    }
    if let Some(project) = &options.which.project
        && project != &opened.vm.project
    {
        return Err(usage(format!(
            "the backup is from project {}",
            opened.vm.project
        )));
    }
    if let Some(vm) = &target
        && (opened.manifest.vm != vm.metadata.id.parse::<VmId>()?
            || opened.backup.node != vm.status.node.id)
    {
        return Err(usage("the backup does not belong to the VM being replaced"));
    }
    if options.over && opened.backup.node != opened.manifest.node && wish.made_by.is_none() {
        return Err(usage(
            "the backup was made on another node; choose its maker with --from-node",
        ));
    }
    if wish.on.is_none() && opened.backup.node != opened.manifest.node {
        return Err(usage(format!(
            "this copy is on {}. Use --on to choose the node that receives the backup key",
            node_name(Some(&roster), opened.backup.node)
        )));
    }
    say_which(&opened, &roster);
    match target {
        Some(vm) => over(app, &client, &options, &vm, &opened).await,
        None => beside(app, &client, options, opened).await,
    }
}

/// The VM, if its disks can be replaced now.
async fn stopped(client: &Client, which: &Which) -> anyhow::Result<Vm> {
    let vm = which.get(client).await?;
    if vm.status.phase != VmPhase::Stopped {
        return Err(usage(format!(
            "{} is {}, and its disks can only be replaced while it is stopped; stop it with `roost \
             vm stop`",
            vm.metadata.name, vm.status.phase
        )));
    }
    Ok(vm)
}

/// A node knows the names only of the VMs that it backed up itself.
fn may_have_name(all: &[Backup], wish: &Wish) -> bool {
    let is_name = wish.backup.is_none() && matches!(wish.vm, Some(VmRef::Name(_)));
    is_name && all.iter().any(is_nameless)
}

fn is_nameless(backup: &Backup) -> bool {
    backup.vm_name.is_none() && backup.problem.is_none()
}

// A rename or a change of recovery key can separate two backups of the same VM.
async fn learn_names(client: &Client, roster: &Roster, all: &mut [Backup], key: &Key) {
    for backup in all.iter_mut().filter(|backup| is_nameless(backup)) {
        if let Ok(opened) = Opened::open(client, roster, backup, key).await {
            backup.vm_name = Some(opened.vm.name);
            backup.project = Some(opened.vm.project);
        }
    }
}

/// Nobody should find out later that it was the backup of another day.
fn say_which(opened: &Opened, roster: &Roster) {
    let backup = &opened.backup;
    let how = match backup.how {
        HowTaken::Stopped => "after its guest had shut down",
        HowTaken::PowerCut => "after its power was cut, so its disks are as after a power failure",
        HowTaken::Unknown => "in a way that this version of Roost does not know",
    };
    output::explain(format!(
        "\n    {} as of {}\n    {}\n\nMade by {}, {how}. Restoring on {}.\n",
        opened.vm.name,
        output::time(backup.taken_at),
        ago(backup.taken_at, parse::now()),
        node_name(Some(roster), backup.made_by),
        node_name(Some(roster), backup.node),
    ));
    if !opened.vm.unknown.is_empty() {
        output::warn(format!(
            "this version of Roost does not know a part of what the VM was, and leaves it out: {}",
            output::joined(&opened.vm.unknown)
        ));
    }
    for left_out in &opened.manifest.left_out {
        output::warn(format!(
            "not in the backup: {}: {}",
            left_out.what, left_out.why
        ));
    }
}

fn ago(then: UnixMillis, now: UnixMillis) -> String {
    let minutes = now.0.saturating_sub(then.0) / 60_000;
    let (count, unit) = match minutes {
        0 => return "less than a minute ago".into(),
        1..120 => (minutes, "minute"),
        120..2_880 => (minutes / 60, "hour"),
        _ => (minutes / 1_440, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

async fn over(
    app: &App,
    client: &Client,
    options: &Restore,
    vm: &Vm,
    opened: &Opened,
) -> anyhow::Result<()> {
    let name = &vm.metadata.name;
    let disks = output::joined(opened.backup.disks.keys());
    output::note(format!(
        "{name} gets these disks as they were then: {disks}. Those that it has now become volumes, \
         named {name}-DISK-before-TIME."
    ));
    if !options.yes && !confirmed(name)? {
        return Err(usage("nothing was changed; say --yes to replace the disks"));
    }
    let body = RestoreVm {
        backup: opened.backup.id,
        access: opened.access(options.force)?,
    };
    let path = VmPath {
        vm: VmRef::Id(vm.metadata.id.parse()?),
    };
    let query = ProjectQuery::default();
    let operation = client.call(&ops::VM_RESTORE, path.clone(), query, body);
    let operation = operation.await?;
    if options.no_wait {
        return print_operation(app, &operation);
    }
    let done = app.finish_operation_within(client, &operation, time_to_read(&opened.backup));
    done.await?;
    vm::print(app, &vm::get(client, path, None).await?)?;
    output::note(format!("start it with `roost vm start {name}`"));
    Ok(())
}

fn confirmed(name: &Name) -> io::Result<bool> {
    if !terminal::is_interactive() {
        return Ok(false);
    }
    eprint!("Type {name} to go on: ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == name.as_str())
}

fn time_to_read(backup: &Backup) -> Duration {
    time_for(backup.disks.values().sum())
}

async fn beside(
    app: &App,
    client: &Client,
    options: Restore,
    opened: Opened,
) -> anyhow::Result<()> {
    let (backup, old) = (&opened.backup, &opened.vm);
    let Changes {
        to_project,
        backend,
        storage,
        cpus,
        memory,
        network,
        agent,
    } = options.changes;
    let mut spec = spec_for(&old.spec, backup, storage.as_ref());
    if let Some(backend) = backend {
        if let Some(required) = &spec.placement.require.backend
            && *required != backend
        {
            return Err(usage(format!(
                "this backup requires the {required} backend, omit --backend to keep it"
            )));
        }
        spec.placement.require.backend = Some(backend);
        spec.placement.prefer.backend = None;
    }
    spec.cpu.vcpus = cpus.or(spec.cpu.vcpus);
    spec.memory.mib = memory.or(spec.memory.mib);
    spec.agent.install = agent.map(Into::into).or(spec.agent.install);
    if let Some(network) = network {
        let nic = NicSpec {
            network: network.clone(),
            ..NicSpec::default()
        };
        let nic = (network.as_str() != "none").then(|| (Name::default_nic(), nic));
        spec.nics = Some(nic.into_iter().collect());
    }
    let body = RestoreBackup {
        id: None,
        name: options.new_name.unwrap_or_else(|| old.name.clone()),
        project: to_project.unwrap_or_else(|| old.project.clone()),
        labels: old.labels.clone(),
        spec,
        identity: old.identity.clone(),
        access: opened.access(options.force)?,
    };
    let path = BackupPath {
        node: NodeRef::Id(backup.node),
        backup: backup.id,
    };
    let name = body.name.clone();
    let created = client.call(&ops::BACKUP_RESTORE, path, NoQuery {}, body);
    let created = created.await?;
    if options.no_wait {
        return vm::print(app, &created.vm);
    }
    let done = app.finish_operation_within(client, &created.operation, time_to_read(backup));
    done.await?;
    let path = VmPath {
        vm: VmRef::Id(created.vm.metadata.id.parse()?),
    };
    vm::print(app, &vm::get(client, path, None).await?)?;
    output::note(format!(
        "it is stopped; its system does what it did then, so think of that before `roost vm start \
         {name}`"
    ));
    Ok(())
}

/// What the VM was, with disks for the content of the backup. It gets no rights over other VMs, and
/// runs where the backup is.
fn spec_for(old: &VmSpec, backup: &Backup, storage: Option<&Name>) -> VmSpec {
    let mut spec = old.for_clone();
    spec.placement.target = PlacementTarget::Auto;
    let disk = |(name, bytes): (&Name, &u64)| {
        let before = old.disks.get(name).cloned();
        let mut disk = before.unwrap_or_else(|| DiskSpec::new(DiskSource::Blank));
        disk.source = DiskSource::Blank;
        disk.size = Some(GiB(bytes.div_ceil(1 << 30)));
        if let Some(storage) = storage {
            disk.storage = storage.clone();
        }
        (name.clone(), disk)
    };
    spec.disks = backup.disks.iter().map(disk).collect();
    spec
}

#[cfg(test)]
mod tests {
    use roost_spec::{CloudInitSpec, MAX_EPHEMERAL_SECONDS};

    use super::*;

    fn a_backup(disks: &[(&str, u64)]) -> Backup {
        let disks: BTreeMap<_, _> = disks.iter().copied().collect();
        serde_json::from_value(serde_json::json!({
            "id": "018bcfe5-6800-7000-8000-000000000001",
            "node": "n_aaaaaaaaaaaaaaaaaaaaaaaaaa", "root": "usb",
            "vm": "018bcfe5-6800-7000-8000-000000000002", "vmName": "db", "project": null,
            "madeBy": "n_aaaaaaaaaaaaaaaaaaaaaaaaaa", "origin": "member",
            "fleet": "f_aaaaaaaaaaaaaaaaaaaaaaaaaa", "takenAt": 0, "how": "stopped",
            "disks": disks, "leftOut": [], "number": 1, "bytes": 0, "staysUntil": 0,
            "problem": null,
        }))
        .unwrap()
    }

    #[test]
    fn a_new_vm_has_disks_for_the_backup_and_no_rights_over_others() {
        let old: VmSpec = serde_json::from_value(serde_json::json!({
            "disks": {
                "root": { "source": { "image": "debian-13" }, "size": 20, "storage": "fast" },
                "data": { "source": { "volume": "data" }, "bootOrder": 2 },
            },
            "placement": { "target": { "node": "attic" } },
            "delegate": { "privileges": ["vm.read"] },
        }))
        .unwrap();
        let backup = a_backup(&[("data", (1 << 30) + 1), ("root", 20 << 30)]);
        let spec = spec_for(&old, &backup, None);
        assert_eq!(spec.delegate, None);
        assert_eq!(spec.placement.target, PlacementTarget::Auto);
        let disks: Vec<_> = (spec.disks.iter())
            .map(|(name, disk)| {
                (
                    name.as_str(),
                    disk.size,
                    disk.storage.as_str(),
                    disk.boot_order,
                )
            })
            .collect();
        assert_eq!(
            disks,
            [
                ("data", Some(GiB(2)), "default", Some(2)),
                ("root", Some(GiB(20)), "fast", None),
            ]
        );
        assert!(
            spec.disks
                .values()
                .all(|disk| disk.source == DiskSource::Blank)
        );
        let slow = "slow".parse().unwrap();
        let spec = spec_for(&old, &backup, Some(&slow));
        assert!(spec.disks.values().all(|disk| disk.storage == slow));
    }

    /// It may be from before anybody had to say that a VM stays, and from before there was a limit.
    #[test]
    fn a_vm_lives_as_long_as_the_old_one_or_for_as_long_as_a_new_one_may() {
        let year = 365 * 24 * 60 * 60;
        let backup = a_backup(&[("root", 1 << 30)]);
        for (old, persistent, delete_after) in [
            (serde_json::json!({}), true, None),
            (
                serde_json::json!({ "onExpire": "delete", "ttlSeconds": 60 }),
                false,
                Some(60),
            ),
            (
                serde_json::json!({ "onExpire": "delete", "ttlSeconds": year }),
                false,
                Some(MAX_EPHEMERAL_SECONDS),
            ),
        ] {
            let old = serde_json::from_value(old).unwrap();
            let spec = spec_for(&old, &backup, None);
            assert_eq!(spec.persistent, Some(persistent));
            assert_eq!(spec.delete_after_seconds, delete_after);
            assert_eq!((spec.ttl_seconds, spec.on_expire), (None, None));
        }
    }

    /// Otherwise Debian looks for the network card of the machine that had the volume first.
    #[test]
    fn a_system_from_a_volume_is_set_up_anew_in_another_machine() {
        let backup = a_backup(&[("root", 1 << 30)]);
        let cloud_init = |source| {
            let old = serde_json::json!({ "disks": { "root": { "source": source } } });
            let old = serde_json::from_value(old).unwrap();
            spec_for(&old, &backup, None).cloud_init
        };
        let volume = serde_json::json!({ "volume": "old" });
        assert_eq!(cloud_init(volume), Some(CloudInitSpec::default()));
        // It may have been an installer that such data answers.
        assert_eq!(cloud_init("blank".into()), None);
    }

    #[test]
    fn the_age_of_a_backup_is_easy_to_grasp() {
        let minute = 60_000;
        for (minutes, text) in [
            (0, "less than a minute ago"),
            (1, "1 minute ago"),
            (119, "119 minutes ago"),
            (150, "2 hours ago"),
            (3 * 1_440 + 5, "3 days ago"),
        ] {
            let now = UnixMillis(minutes * minute);
            assert_eq!(ago(UnixMillis(0), now), text);
        }
        // A clock can be wrong.
        let later = ago(UnixMillis(5 * minute), UnixMillis(0));
        assert_eq!(later, "less than a minute ago");
    }
}
