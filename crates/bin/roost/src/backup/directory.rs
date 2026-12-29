//! Backups in a directory that this machine can read, when there is no fleet to ask.

use std::{fs, io, io::Read as _, path::Path};

use anyhow::{Context as _, bail};
use roost_age::Key;
use roost_auth::{NodeRef, PublicKey};
use roost_backup_core::{
    BACKUP_KEY, BackedUpVm, BackupDir, DEFINITION, EfiStore, FORMAT, FORMAT_FILE, MANIFEST,
    Manifest, PieceList, SIGNATURE, SeriesDir, chunk_path, list_file,
};
use roost_types::{BackupId, Name, Sha256, UnixMillis};
use serde::Serialize;

use super::{all, choose, key::KeyOption, node_id, opened, opened::Opened};
use crate::{
    app::App,
    exit::{failed, not_found, usage},
    output::{self, Row},
};

/// None of the small files of a backup is larger, unless somebody made it so to fill the memory.
const MAX_FILE: u64 = 16 << 20;
const CHECKS: &str = "Inspection checks disk lists against the signed manifest and looks for \
                      each piece as a regular file. Restore checks the contents of the pieces.";

#[derive(Debug, clap::Args)]
pub struct Open {
    /// The id of a backup of the fleet, or the directory where a node kept backups.
    #[arg(value_name = "ID|DIRECTORY")]
    what: String,
    /// Show this backup of the directory with everything that the VM was.
    #[arg(value_name = "ID")]
    backup: Option<BackupId>,
    /// The node that has the backup, if there is more than one.
    #[arg(long, value_name = "NODE")]
    on: Option<NodeRef>,
    #[command(flatten)]
    key: KeyOption,
}

#[cfg(test)]
pub fn binding() -> crate::bindings::Binding {
    use roost_api::ops;

    crate::bindings::bind("open", &ops::BACKUP_OPEN)
        .needs(&ops::BACKUP_LIST)
        .needs(&ops::ROSTER_GET)
        .note(
            "with the id of a backup, a node opens it; with a directory, this machine reads the \
             backups in it and asks no node",
        )
}

/// A backup as it lies in the directory.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Found {
    id: BackupId,
    /// Where it is in the directory.
    path: String,
    /// What it says about itself, signed by the node in it.
    manifest: Option<Manifest>,
    // Two signed manifests can differ in fields unknown to this client.
    #[serde(skip)]
    digest: Option<Sha256>,
    vm: Option<BackedUpVm>,
    /// Why it cannot be read or not be believed.
    problem: Option<String>,
}

impl Row for Found {
    const HEADER: &'static [&'static str] = &["TAKEN", "VM", "PROJECT", "MADE BY", "STATE", "ID"];

    fn cells(&self) -> Vec<String> {
        let manifest = self.manifest.as_ref();
        let vm = self.vm.as_ref();
        let time = |manifest: &Manifest| output::time(manifest.taken_at);
        vec![
            manifest.map(time).unwrap_or_default(),
            output::maybe(vm.map(|vm| &vm.name)),
            output::maybe(vm.map(|vm| &vm.project)),
            output::maybe(manifest.map(|manifest| &manifest.node)),
            self.problem
                .clone()
                .unwrap_or_else(|| "files present".to_owned()),
            self.id.to_string(),
        ]
    }
}

pub async fn open(app: &App, options: Open) -> anyhow::Result<()> {
    let id = options.what.parse::<BackupId>();
    let (Ok(id), None) = (id, options.backup) else {
        return open_directory(app, &options);
    };
    let client = app.client().await?;
    let roster = client.roster().await?;
    let on = options.on.as_ref().map(|node| node_id(&roster, node));
    let wish = choose::Wish {
        backup: Some(id),
        on: on.transpose()?,
        ..choose::Wish::default()
    };
    let list = all(&client, roost_api::BackupQuery::default()).await?;
    output::unreachable(&list.unreachable);
    let backup = choose::choose(&list.items, &wish, Some(&roster))?;
    let opened = Opened::open(&client, &roster, &backup, &options.key.read()?).await?;
    show(app, None, &opened.manifest, &opened.vm)
}

fn open_directory(app: &App, options: &Open) -> anyhow::Result<()> {
    if options.on.is_some() {
        return Err(usage("--on is for a backup of the fleet"));
    }
    let store = Path::new(&options.what);
    let format = read(&store.join(FORMAT_FILE)).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => usage(format!(
            "{} is neither the id of a backup nor a directory where a node kept backups",
            store.display()
        )),
        _ => anyhow::Error::from(error).context(format!("reading {}", store.display())),
    })?;
    if format.trim_ascii_end() != FORMAT.as_bytes() {
        return Err(usage(format!(
            "{} has backups in a form that this version of Roost does not know",
            store.display()
        )));
    }
    let key = options.key.read()?;
    let mut found = Vec::new();
    for (series, path) in series(store)? {
        in_series(store, &series, &path, &key, options.backup, &mut found)
            .with_context(|| format!("reading {path}"))?;
    }
    found.sort_by_key(|found: &Found| {
        let taken_at = found.manifest.as_ref().map(|manifest| manifest.taken_at);
        (taken_at.unwrap_or(UnixMillis(0)), found.id)
    });
    if let Some(id) = options.backup {
        // Even a damaged copy can identify another VM. Only matching signed manifests are interchangeable.
        let mut digests = found.iter().filter_map(|copy| copy.digest);
        if let Some(first) = digests.next()
            && digests.any(|other| other != first)
        {
            bail!("different backups have the same id {id}");
        }
        let one = found
            .into_iter()
            .min_by_key(|copy| copy.problem.is_some())
            .ok_or_else(|| not_found(format!("there is no backup {id}")))?;
        if let Some(problem) = one.problem {
            output::warn(problem);
            return Err(failed());
        }
        return match (&one.manifest, &one.vm) {
            (Some(manifest), Some(vm)) => show(app, Some((store, &one.path)), manifest, vm),
            _ => Err(failed()),
        };
    }
    if app.is_json() {
        return output::json(&found);
    }
    output::rows(&found)?;
    if !found.is_empty() {
        output::explain(format!(
            "\n{CHECKS}\nNever run a script from the backup directory. Inspect a backup with\n    \
             roost backup open {} ID\nCompare the node ID and its public key with your recovery \
             sheet before restoring.\n\nTo restore the VM, add the directory to a node's \
             backupRoots and run\n    roost vm restore VM --backup ID --as NAME --on NODE\n\
             Use --force only after verifying the original node if the fleet has changed.",
            quoted(store)
        ));
    }
    Ok(())
}

/// Everything about one backup. `place` is where it lies, if this machine can read it.
fn show(
    app: &App,
    place: Option<(&Path, &str)>,
    manifest: &Manifest,
    vm: &BackedUpVm,
) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(&serde_json::json!({ "manifest": manifest, "vm": vm }));
    }
    let how = serde_json::to_value(manifest.how)?;
    let mut lines = vec![
        ("backup".to_owned(), manifest.backup.to_string()),
        ("taken".to_owned(), output::time(manifest.taken_at)),
        (
            "how".to_owned(),
            how.as_str().unwrap_or_default().to_owned(),
        ),
        ("made by".to_owned(), manifest.node.to_string()),
        ("its key".to_owned(), manifest.signer.to_string()),
    ];
    for (name, disk) in &manifest.disks {
        lines.push((format!("disk {name}"), output::bytes(disk.size)));
    }
    output::flatten("vm", &serde_json::to_value(vm)?, &mut lines);
    output::fields(&lines)?;
    if let Some((store, path)) = place {
        output::explain(format!(
            "\n{CHECKS}\nCompare the node ID and its public key above with your recovery sheet. \
             Stop if either differs.\nNever run a script from the backup directory. \
             These commands use the helper built into the installed Roost client.\n\
             Work in a new private directory outside the backups. Replace KEYFILE with the \
             path to your recovery sheet or key file.\n\
             Each command writes one raw disk and needs age 1.3 or newer, jq, zstd, OpenSSL \
             and GNU coreutils.\n{}",
            commands(store, path, &manifest.signer, manifest.disks.keys())?
        ));
    }
    Ok(())
}

fn quoted(path: &Path) -> String {
    let path = output::clean(&path.display().to_string()).replace('\n', "\\n");
    format!("'{}'", path.replace('\'', r"'\''"))
}

fn commands<'a>(
    store: &Path,
    path: &str,
    node: &PublicKey,
    disks: impl Iterator<Item = &'a String>,
) -> anyhow::Result<String> {
    // Recovery commands run in a fresh directory, even when the store was named relatively.
    let backup = quoted(&std::path::absolute(store)?.join(path));
    let mut lines = Vec::new();
    for disk in disks {
        // Each name must be safe as both a shell word and a local output file.
        if EfiStore::from_disk(disk).is_none() && disk.parse::<Name>().is_err() {
            bail!("invalid disk name in the backup");
        }
        lines.push(format!(
            "    roost backup helper | sh -s -- KEYFILE {node} {backup} {disk} {disk}.raw"
        ));
    }
    Ok(lines.join("\n"))
}

/// Every directory that is named like a series, by its path below the store.
fn series(store: &Path) -> anyhow::Result<Vec<(SeriesDir, String)>> {
    let below = |path: &str| -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(store.join(path))? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    };
    let mut found = Vec::new();
    for fleet in below("")?.iter().filter(|name| name.starts_with("fleet-")) {
        for node in below(fleet)? {
            for vm in below(&format!("{fleet}/{node}"))? {
                for id in below(&format!("{fleet}/{node}/{vm}"))? {
                    if let Ok(series) = SeriesDir::parse(fleet, &node, &vm, &id) {
                        found.push((series, series.path()));
                    }
                }
            }
        }
    }
    Ok(found)
}

fn in_series(
    store: &Path,
    series: &SeriesDir,
    path: &str,
    key: &Key,
    wanted: Option<BackupId>,
    found: &mut Vec<Found>,
) -> anyhow::Result<()> {
    let series_path = store.join(path);
    let sealed_key = read(&series_path.join(BACKUP_KEY));
    for entry in fs::read_dir(&series_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(directory) = name
            .to_str()
            .and_then(|name| name.parse::<BackupDir>().ok())
        else {
            continue;
        };
        if wanted.is_some_and(|id| id != directory.backup) {
            continue;
        }
        let path = format!("{path}/{}", directory.as_str());
        let mut backup = Found {
            id: directory.backup,
            path,
            manifest: None,
            digest: None,
            vm: None,
            problem: None,
        };
        let directory_path = entry.path();
        let content =
            |name: &str| read(&directory_path.join(name)).with_context(|| name.to_owned());
        let mut check = || -> anyhow::Result<()> {
            if !entry.file_type()?.is_dir() {
                bail!("not a backup directory");
            }
            let bytes = content(MANIFEST)?;
            let manifest = Manifest::open(&bytes, &content(SIGNATURE)?)?;
            manifest.check_place(series, &directory)?;
            // The offline helper also checks the signed UTC timestamp in the directory name.
            let expected = BackupDir::new(manifest.backup, manifest.taken_at);
            if directory != expected {
                bail!("the signed backup belongs in {}", expected.as_str());
            }
            backup.digest = Some(Sha256::of(&bytes));
            let manifest = backup.manifest.insert(manifest);
            let sealed_key = sealed_key
                .as_ref()
                .map_err(|error| anyhow::anyhow!("reading {BACKUP_KEY}: {error}"))?;
            backup.vm = Some(opened::unseal(manifest, sealed_key, &content(DEFINITION)?, key)?.0);
            check_disks(&series_path, &directory_path, manifest)
        };
        if let Err(error) = check() {
            backup.problem = Some(format!("{error:#}"));
        }
        found.push(backup);
    }
    Ok(())
}

fn check_disks(series: &Path, directory: &Path, manifest: &Manifest) -> anyhow::Result<()> {
    for (disk, info) in &manifest.disks {
        let name = list_file(disk);
        // As on the node, allow a header and one line per part (20 digits, space, digest, newline).
        let limit = (64 + 86 * PieceList::new(info.size).parts()).min(1 << 30);
        let bytes = read_up_to(&directory.join(&name), limit).with_context(|| name.clone())?;
        let list = manifest.list(disk, &bytes)?;
        for piece in list.pieces.values() {
            check_piece(series, Path::new(&chunk_path(piece)))
                .with_context(|| format!("{name}: piece {piece}"))?;
        }
    }
    Ok(())
}

fn check_piece(series: &Path, piece: &Path) -> io::Result<()> {
    // A symlink anywhere under the series could point outside the backup.
    let mut path = series.to_owned();
    if let Some(parent) = piece.parent() {
        for part in parent {
            path.push(part);
            if !fs::symlink_metadata(&path)?.is_dir() {
                return Err(io::Error::other("not a directory"));
            }
        }
    }
    if !fs::symlink_metadata(series.join(piece))?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    read_up_to(path, MAX_FILE)
}

fn read_up_to(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    // Opening a pipe that somebody has put there would wait for ever.
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mut content = Vec::new();
    let file = fs::File::open(path)?;
    if file.take(limit + 1).read_to_end(&mut content)? as u64 > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(content)
}
