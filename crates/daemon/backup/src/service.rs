use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use roost_api::{Backup, BackupAccess, BackupOrigin, OpenedBackup, Problem, ProblemCode, ops};
use roost_auth::{Permit, PolicyKind, Signed, Target};
use roost_backup_core::{
    BackedUpVm, BackupDoor, DEFINITION, DiskInfo, EfiStore, KeyLabel, MANIFEST, Manifest,
    PieceList, SIGNATURE, SeriesDir, SeriesInfo, list_file, wire::Secret,
};
use roost_fleet_core::{Membership, Roster};
use roost_host::Zeroizing;
use roost_hostfx::Paths;
use roost_privd_proto::{ArchiveJob, ArchiveKind, CoreRequest, HostReply, HostRequest, PoolId};
use roost_service::{About, Backend, BackupService, Deps, FillVolumes, TakeBackup, WantedBackup};
use roost_store::Expect;
use roost_types::{
    BackupId, BackupRoot, Bytes64, HowTaken, Millis, Name, SeriesId, Sha256, UniqueName,
    UnixMillis, VmId, VolumeId,
};

use crate::{
    keeper::{Keeper, KeeperError, Kept},
    place::Disks,
    rows::{NameRow, RootRow, SeriesRow},
    transfer::{Filling, Memory, Reading, Taken, TransferError},
};

/// How long a person has to find his recovery key.
const DOOR_OPEN: Millis = Millis(60 * 60 * 1_000);
/// Somebody else uses the backups of the same VM. A backup that is read already is worth more
/// patience than one that has not begun.
const SHORT: Duration = Duration::from_secs(30);
const LONG: Duration = Duration::from_secs(60 * 60);
const DAY: u64 = 24 * 60 * 60 * 1_000;

pub fn new(deps: Deps) -> Arc<dyn BackupService> {
    Arc::new(Backups {
        deps,
        doors: Mutex::default(),
    })
}

struct Backups {
    deps: Deps,
    /// By recipient. Nobody writes them down, so after a restart a restore begins anew.
    doors: Mutex<HashMap<String, Door>>,
}

/// A key for one restore, of which only this node has the secret half.
#[derive(Clone)]
struct Door {
    backup: BackupId,
    manifest: Sha256,
    until: UnixMillis,
    secret: Secret,
    /// The key of the backup, encrypted to this one.
    key: Option<Vec<u8>>,
}

fn conflict(message: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, message)
}

fn internal(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Internal, error.to_string())
}

impl From<KeeperError> for Problem {
    fn from(error: KeeperError) -> Self {
        let is_full = matches!(&error, KeeperError::Io { source, .. } if matches!(
            source.kind(),
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded
        ));
        if is_full {
            return conflict(format!("the disk with the backups is full: {error}")).with_hint(
                "nothing of the new backup stays there; make room, or choose another disk",
            );
        }
        let code = match &error {
            KeeperError::Missing => ProblemCode::NotFound,
            KeeperError::Busy | KeeperError::Damaged(_) => ProblemCode::Conflict,
            KeeperError::NoStore(_) | KeeperError::Leaving => ProblemCode::Unavailable,
            KeeperError::Io { .. } => ProblemCode::Unavailable,
        };
        let has_no_directory = matches!(&error, KeeperError::Io { source, .. } if matches!(
            source.kind(),
            ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        ));
        let problem = Self::new(code, error.to_string());
        if !has_no_directory {
            return problem;
        }
        #[cfg(target_os = "macos")]
        return problem
            .with_hint("mount its disk and choose a private backup directory owned by this user");
        #[cfg(not(target_os = "macos"))]
        problem.with_hint(
            "mount its disk; the directory has to exist and to belong to the user that roostd runs \
             as, and the systemd unit of roostd needs it in ReadWritePaths",
        )
    }
}

impl From<TransferError> for Problem {
    fn from(error: TransferError) -> Self {
        let code = match error {
            TransferError::Keeper(error) => return error.into(),
            TransferError::Archive(_) => ProblemCode::Internal,
            TransferError::Full => ProblemCode::Conflict,
        };
        Self::new(code, error.to_string())
    }
}

/// The disk can take its time, and the runtime has other work.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Problem> + Send + 'static,
) -> Result<T, Problem> {
    let done = tokio::task::spawn_blocking(work).await;
    done.unwrap_or_else(|error| Err(internal(error)))
}

fn mac_efi(store: Option<EfiStore>) -> Result<EfiStore, Problem> {
    match store {
        Some(store @ (EfiStore::ArmVirt | EfiStore::Vz)) => Ok(store),
        Some(EfiStore::Ovmf) => Err(conflict(
            "the x86 OVMF layout cannot be restored on this Mac",
        )),
        None => Err(conflict(
            "the Mac backup requires a pinned EFI variable store",
        )),
    }
}

fn signed_efi(manifest: &Manifest, expected: Option<EfiStore>) -> Result<EfiStore, Problem> {
    let (store, disk) = manifest
        .disks
        .iter()
        .find_map(|(name, disk)| Some((EfiStore::from_disk(name)?, disk)))
        .ok_or_else(|| conflict("the backup has no EFI variables"))?;
    // A fake host has a placeholder in place of the OVMF template.
    let target = expected.unwrap_or(EfiStore::Ovmf);
    if store != target {
        return Err(conflict(format!(
            "backup EFI format {} does not match {}",
            store.disk(),
            target.disk()
        ))
        .with_hint("restore on a node with the original firmware layout"));
    }
    if disk.image.is_some() || (expected.is_some() && disk.size != store.bytes()) {
        return Err(conflict(format!(
            "backup EFI format {} requires a raw variable store of {} bytes, found {} bytes",
            store.disk(),
            store.bytes(),
            disk.size
        )));
    }
    Ok(store)
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The memory of the last backup of a VM, see [`Memory`].
fn memory_file(paths: &Paths, vm: VmId, root: &Name) -> PathBuf {
    paths.daemon().join("backups").join(format!("{vm}.{root}"))
}

/// That of a backup which is not finished.
fn new_memory_file(paths: &Paths, vm: VmId, root: &Name) -> PathBuf {
    memory_file(paths, vm, root).with_extension(format!("{root}.new"))
}

fn read_memory(path: &Path) -> Option<Memory> {
    postcard::from_bytes(&std::fs::read(path).ok()?).ok()
}

fn write_memory(path: &Path, memory: &Memory) -> std::io::Result<()> {
    let bytes = postcard::to_stdvec(memory).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

/// The project of a backup, if this fleet still has it. Whoever never was in the fleet says nothing
/// about its projects.
fn project_of(roster: &Roster, manifest: &Manifest) -> Option<UniqueName> {
    if manifest.fleet != roster.fleet_id() || roster.membership(&manifest.node) == Membership::Never
    {
        return None;
    }
    let policy = roster.policy();
    let mut names = policy.projects.keys();
    names.find_map(|name| {
        let project = policy.unique(PolicyKind::Project, name)?;
        (project.id == manifest.project).then_some(project)
    })
}

/// Everything that the thread needs which writes a backup.
struct Writing {
    root: BackupRoot,
    keeper: Arc<Keeper>,
    dir: SeriesDir,
    row: SeriesRow,
    /// Only for a new series.
    new_key: Option<Vec<u8>>,
    known: Memory,
}

impl Backups {
    fn root(&self, name: &Name) -> Result<BackupRoot, Problem> {
        let root = self.deps.config.backup_roots.get(name);
        root.cloned().ok_or_else(|| {
            let detail = format!("this node has no directory for backups called {name}");
            Problem::new(ProblemCode::NotFound, detail)
        })
    }

    /// Whom a backup in this project is encrypted to.
    async fn recipients(&self, project: &UniqueName) -> Result<Vec<String>, Problem> {
        let fleet = self.deps.late.fleet()?;
        let known = || {
            let roster = fleet.roster();
            let keys = roster.backup_keys().filter(|(_, key)| {
                let only = key.spec.project.as_ref();
                only.is_none_or(|only| only == project)
            });
            keys.map(|(_, key)| key.spec.recipient).collect()
        };
        let mut recipients: BTreeSet<_> = known();
        // Whoever has just made one goes on with a backup, and this node may not have heard of it.
        if recipients.is_empty() && fleet.catch_up().await.is_ok() {
            recipients = known();
        }
        if recipients.is_empty() {
            return Err(
                conflict("there is no recovery key, so nobody could ever open the backup")
                    .with_hint("make one with `roost backup init`"),
            );
        }
        Ok(recipients.into_iter().collect())
    }

    /// The directory, made a store if it is new.
    async fn keeper(&self, name: &Name) -> Result<Arc<Keeper>, Problem> {
        self.store(name, true)
            .await?
            .ok_or_else(|| internal("a backup directory was not opened"))
    }

    /// The directory, if it has backups. Looking for some does not write anything there.
    async fn keeper_to_read(&self, name: &Name) -> Result<Option<Arc<Keeper>>, Problem> {
        self.store(name, false).await
    }

    async fn store(&self, name: &Name, create: bool) -> Result<Option<Arc<Keeper>>, Problem> {
        let (path, known) = self.known(name).await?;
        #[cfg(target_os = "macos")]
        let mac = self.mac().then(|| self.deps.host.clone());
        let found = blocking(move || {
            #[cfg(target_os = "macos")]
            if let Some(host) = mac {
                if !host.supports_mac_backup() {
                    return Err(Problem::new(
                        ProblemCode::NotImplemented,
                        "macOS backup requires both archive helpers",
                    ));
                }
                return Ok(Keeper::on_mac(&path, host.paths(), known, create)?.map(Arc::new));
            }
            if !create && !known && !Keeper::is_there(&path)? {
                return Ok(None);
            }
            Ok(Some(Arc::new(Keeper::open(&path, known || !create)?)))
        });
        let found = found.await?;
        if found.is_some() && !known {
            self.remember(name).await?;
        }
        Ok(found)
    }

    /// Where the directory is, and whether this node has seen backups there.
    async fn known(&self, name: &Name) -> Result<(PathBuf, bool), Problem> {
        let path = self.root(name)?.path;
        let key = name.to_string();
        let known = (self.deps.store).read(move |tx| tx.get::<RootRow>(&key));
        let known = known.await?.is_some_and(|known| known.record.path == path);
        Ok((path.into(), known))
    }

    async fn remember(&self, name: &Name) -> Result<(), Problem> {
        let row = RootRow {
            name: name.clone(),
            path: self.root(name)?.path,
        };
        (self.deps.store)
            .write(move |tx| tx.put(&row, Expect::Any))
            .await?;
        Ok(())
    }

    fn own_dir(&self, vm: VmId, series: SeriesId) -> Result<SeriesDir, Problem> {
        Ok(SeriesDir {
            fleet: self.deps.late.fleet()?.roster().fleet_id(),
            node: self.deps.node.id,
            vm,
            series,
        })
    }

    /// Goes on with the key of the last backup as long as no node has seen it, it is for the same
    /// people, and the VM has the name that the key says.
    async fn series(
        &self,
        backup: &TakeBackup,
        keeper: Arc<Keeper>,
        now: UnixMillis,
    ) -> Result<Writing, Problem> {
        let recipients = self.recipients(&backup.project).await?;
        let readers = (recipients.iter())
            .map(|reader| Sha256::of(reader.as_bytes()))
            .collect();
        let key = SeriesRow::key_of(backup.vm, &backup.root);
        let last = self.deps.store.read(move |tx| tx.get::<SeriesRow>(&key));
        let last = last.await?.map(|last| last.record);
        let root = self.root(&backup.root)?;
        let label = |series| -> Result<String, Problem> {
            let label = KeyLabel {
                series: self.own_dir(backup.vm, series)?,
                project: backup.definition.project.clone(),
                vm: backup.definition.name.clone(),
            };
            Ok(label.to_string())
        };
        let last = match last.filter(|last| last.readers == readers) {
            Some(last) if last.label != label(last.series)? => None,
            Some(last) => {
                let (dir, keeper) = (self.own_dir(backup.vm, last.series)?, keeper.clone());
                let key = blocking(move || Ok(keeper.open_series(&dir)?)).await?;
                (key == Some(last.key)).then_some(last)
            }
            None => None,
        };
        if let Some(row) = last {
            let file = memory_file(self.deps.host.paths(), backup.vm, &backup.root);
            let known = read_memory(&file).filter(|known| known.series == row.series);
            return Ok(Writing {
                root,
                keeper,
                dir: self.own_dir(backup.vm, row.series)?,
                known: known.unwrap_or_else(|| Memory::new(row.series)),
                row,
                new_key: None,
            });
        }
        let mut args = vec!["new-series"];
        args.extend(recipients.iter().map(String::as_str));
        let series = SeriesId::new(now, rand::random());
        let label = label(series)?;
        let made = (self.encrypt("making a key", &args, label.as_bytes())).await?;
        let end = made.iter().position(|byte| *byte == b'\n');
        let (recipient, sealed) = made.split_at(end.ok_or_else(|| internal("no key was made"))?);
        let (recipient, sealed) = (str::from_utf8(recipient).map_err(internal)?, &sealed[1..]);
        Ok(Writing {
            root,
            keeper,
            dir: self.own_dir(backup.vm, series)?,
            row: SeriesRow {
                vm: backup.vm,
                root: backup.root.clone(),
                series,
                recipient: recipient.to_owned(),
                key: Sha256::of(sealed),
                readers,
                digest_key: rand::random(),
                label,
            },
            new_key: Some(sealed.to_vec()),
            known: Memory::new(series),
        })
    }

    async fn archive(
        &self,
        vm: VmId,
        kind: ArchiveKind,
        volumes: Vec<VolumeId>,
    ) -> Result<std::os::unix::net::UnixStream, Problem> {
        let job = ArchiveJob { kind, volumes };
        let request = HostRequest::Core(CoreRequest::Archive { vm, job });
        let started = self.deps.host.call(request).await;
        started.map_err(|refusal| internal(refusal.message))?;
        let stream = self.deps.host.connect_archive(vm).await;
        (stream.and_then(tokio::net::UnixStream::into_std))
            .map_err(|error| internal(format!("connecting to roost-archive: {error}")))
    }

    /// Reads the disks and writes the files that say what is where.
    async fn write(&self, backup: TakeBackup, writing: Writing) -> Result<(), Problem> {
        let now = self.deps.clock.now();
        let vm = &backup.definition;
        let sealed = self.seal(&writing.row.recipient, vm).await?;
        let sizes = backup.disks.values().map(|disk| disk.size.0 << 30).sum();
        let volumes = backup.disks.values().map(|disk| disk.volume);
        let volumes = volumes.chain([backup.nvram]).collect();
        let stream = self.archive(backup.vm, ArchiveKind::Read, volumes).await?;
        let (signer, fleet) = (self.deps.node.signer.clone(), writing.dir.fleet);
        let late = self.deps.late.clone();
        let node = self.deps.node.id;
        let memory = new_memory_file(self.deps.host.paths(), backup.vm, &backup.root);
        let held = self.lock(&writing.keeper, &writing.dir, Keeper::change, SHORT);
        let held = held.await?;
        blocking(move || {
            let _held = held;
            let Writing {
                root,
                keeper,
                dir,
                row,
                known,
                ..
            } = writing;
            let names = backup
                .disks
                .iter()
                .map(|(name, disk)| (name.to_string(), Some(disk.size.0 << 30)));
            let efi = backup.expected_efi.unwrap_or(EfiStore::Ovmf);
            let names: Vec<_> = names
                .chain([(
                    efi.disk().to_owned(),
                    backup.expected_efi.map(EfiStore::bytes),
                )])
                .collect();
            let reading = Reading {
                keeper: &keeper,
                series: &dir,
                disks: &names,
                recipient: &row.recipient,
                digest_key: row.digest_key,
                known: &known,
                room: room(&keeper, &dir, &root, sizes)?,
                leaving: &|| late.is_leaving(),
            };
            let Taken {
                lists,
                memory: found,
            } = reading.run(stream)?;
            let mut files = BTreeMap::new();
            let mut put = |name: &str, content: &[u8]| {
                files.insert(name.to_owned(), Sha256::of(content));
                keeper.put(&dir, backup.id, name, content)
            };
            for (disk, list) in &lists {
                put(&list_file(disk), list.to_text().as_bytes())?;
            }
            put(DEFINITION, &sealed)?;
            let disks = lists.into_iter().map(|(name, list)| {
                let disk = name.parse::<Name>().ok();
                let disk = disk.and_then(|name| backup.disks.get(&name));
                let info = DiskInfo {
                    size: list.size,
                    image: disk.and_then(|disk| disk.image),
                };
                (name, info)
            });
            let manifest = Manifest {
                backup: backup.id,
                taken_at: now,
                how: backup.how,
                fleet,
                node,
                signer: signer.public(),
                vm: backup.vm,
                project: backup.project.id,
                series: SeriesInfo {
                    id: row.series,
                    recipient: row.recipient,
                    digest: row.key,
                },
                disks: disks.collect(),
                left_out: Vec::new(),
                files,
                roost: env!("CARGO_PKG_VERSION").to_owned(),
            };
            let (manifest, signature) = manifest.sign(&*signer).map_err(internal)?;
            keeper.put(&dir, backup.id, MANIFEST, &manifest)?;
            keeper.put(&dir, backup.id, SIGNATURE, &signature)?;
            keeper.sync()?;
            write_memory(&memory, &found)
                .map_err(|error| internal(format!("writing {}: {error}", memory.display())))
        })
        .await
    }

    async fn seal(&self, recipient: &str, vm: &BackedUpVm) -> Result<Vec<u8>, Problem> {
        let json = vm.to_json().map_err(internal)?;
        let what = "encrypting the definition";
        Ok((self.encrypt(what, &["seal", recipient], &json).await?).to_vec())
    }

    async fn encrypt(
        &self,
        what: &str,
        args: &[&str],
        input: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, Problem> {
        let done = self.deps.host.encrypt(args, input).await;
        done.map_err(|error| match error.kind() {
            ErrorKind::Unsupported => Problem::not_implemented("backups of VMs that are pretended"),
            _ => internal(format!("{what}: {error}")),
        })
    }

    /// Every store that can be read, and why the others cannot.
    async fn keepers(&self) -> Result<(Vec<(Name, Arc<Keeper>)>, Vec<String>), Problem> {
        let (mut found, mut problems) = (Vec::new(), Vec::new());
        for name in self.deps.config.backup_roots.keys() {
            match self.keeper_to_read(name).await {
                Ok(Some(keeper)) => found.push((name.clone(), keeper)),
                Ok(None) => {}
                Err(problem) => problems.push(format!("backups in {name}: {}", problem.detail)),
            }
        }
        Ok((found, problems))
    }

    async fn find(
        &self,
        backup: BackupId,
        digest: Option<Sha256>,
    ) -> Result<(Name, Arc<Keeper>, Kept), Problem> {
        let (keepers, mut problems) = self.keepers().await?;
        let mut best: Option<(Name, Arc<Keeper>, Kept)> = None;
        for (name, keeper) in keepers {
            let here = keeper.clone();
            let found = blocking(move || match here.find(backup, digest) {
                Ok(kept) => Ok(Some(kept)),
                Err(KeeperError::Missing) => Ok(None),
                Err(error) => Err(error.into()),
            });
            let kept = match found.await {
                Ok(Some(kept)) => kept,
                Ok(None) => continue,
                Err(error) if error.code == ProblemCode::Unavailable => {
                    problems.push(format!("backups in {name}: {}", error.detail));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some((_, _, other)) = &best
                && !kept.prefer(other)?
            {
                continue;
            }
            best = Some((name, keeper, kept));
        }
        if let Some(found) = best {
            return Ok(found);
        }
        if digest.is_some() {
            return Err(conflict(
                "the backup that was opened is missing or has changed",
            ));
        }
        // Whoever only hears that it is not there might think that it is lost.
        match problems.into_iter().next() {
            Some(problem) => Err(Problem::new(ProblemCode::Unavailable, problem)),
            None => Err(KeeperError::Missing.into()),
        }
    }

    fn target_of(&self, kept: &Kept) -> Result<Target, Problem> {
        let roster = self.deps.late.fleet()?.roster();
        let project = kept
            .manifest
            .as_ref()
            .ok()
            .and_then(|manifest| project_of(&roster, manifest));
        Ok(Target::backup(
            kept.name.backup,
            kept.series.vm,
            self.deps.node.id,
            project,
        ))
    }

    async fn permitted(
        &self,
        permit: &Permit,
        digest: Option<Sha256>,
    ) -> Result<(Name, Arc<Keeper>, Kept), Problem> {
        // A store can change after the request was authorized.
        let found = self.find(permit.backup_id()?, digest).await?;
        if permit.target() != &self.target_of(&found.2)? {
            return Err(conflict("the owner of the backup changed"));
        }
        Ok(found)
    }

    async fn view(&self, root: &Name, kept: &Kept) -> Result<Backup, Problem> {
        let roster = self.deps.late.fleet()?.roster();
        let key = kept.series.vm.to_string();
        let named = self.deps.store.read(move |tx| tx.get::<NameRow>(&key));
        let named = named.await?.map(|named| named.record);
        let known = kept.manifest.as_ref().ok();
        let project = known.and_then(|manifest| project_of(&roster, manifest));
        let named = named.filter(|named| project.as_ref() == Some(&named.project));
        let disks = known.map(|manifest| manifest.disks.iter());
        let disks = disks.into_iter().flatten();
        let received = kept.received;
        Ok(Backup {
            id: kept.name.backup,
            node: self.deps.node.id,
            root: root.clone(),
            vm: kept.series.vm,
            vm_name: named.map(|named| named.name),
            project: project.map(|project| project.name),
            made_by: kept.series.node,
            origin: known.map_or(BackupOrigin::Unknown, |manifest| {
                BackupOrigin::of(&roster, manifest)
            }),
            fleet: kept.series.fleet,
            taken_at: known.map_or(kept.name.backup.time(), |manifest| manifest.taken_at),
            how: known.map_or(HowTaken::Unknown, |manifest| manifest.how),
            disks: disks
                .filter_map(|(name, disk)| Some((name.parse().ok()?, disk.size)))
                .collect(),
            left_out: known.map_or_else(Vec::new, |manifest| manifest.left_out.clone()),
            number: received.map_or(0, |received| received.number),
            bytes: received.map_or(0, |received| received.bytes),
            stays_until: self.stays_until(root, kept)?,
            problem: kept.checked().err().map(ToString::to_string),
        })
    }

    fn stays_until(&self, root: &Name, kept: &Kept) -> Result<UnixMillis, Problem> {
        if let Some(received) = kept.received {
            return Ok(received.stays_until);
        }
        // Whoever damages what says it gets nothing deleted earlier.
        let days = u64::from(self.root(root)?.min_age_days);
        Ok(kept.name.backup.time().after(Millis(days * DAY)))
    }

    async fn checked_access(
        &self,
        permit: &Permit,
        access: &BackupAccess,
    ) -> Result<(Backup, Kept), Problem> {
        let id = permit.backup_id()?;
        let door = self.door(&access.door, id)?;
        let (root, _, kept) = self.permitted(permit, Some(door.manifest)).await?;
        let backup = self.view(&root, &kept).await?;
        if let Some(problem) = &backup.problem {
            return Err(conflict(problem.clone()));
        }
        if let Some(doubt) = backup.origin.doubt().filter(|_| !access.force) {
            return Err(conflict(format!(
                "{doubt}, so anybody who can write to the disk may have put this backup there"
            ))
            .with_hint("compare the node with your recovery sheet, and then use --force"));
        }
        Ok((backup, kept))
    }

    fn mac(&self) -> bool {
        cfg!(target_os = "macos") && self.deps.backends != [roost_service::Backend::Fake]
    }

    async fn check_restore_efi(&self, kept: &Kept) -> Result<(), Problem> {
        if self.mac() {
            self.mac_efi_store(kept)?;
        } else {
            let target = if self.deps.backends == [Backend::Fake] {
                None
            } else {
                let facts = self
                    .deps
                    .host
                    .call(CoreRequest::Facts.into())
                    .await
                    .map_err(|refusal| internal(refusal.message))?;
                let HostReply::Facts(facts) = facts else {
                    return Err(internal("the host did not report its architecture"));
                };
                Some(EfiStore::for_qemu(facts.arch))
            };
            let manifest = kept
                .checked()
                .map_err(|error| conflict(error.to_string()))?;
            signed_efi(manifest, target)?;
        }
        Ok(())
    }

    fn mac_efi_store(&self, kept: &Kept) -> Result<EfiStore, Problem> {
        let manifest = kept
            .checked()
            .map_err(|error| conflict(error.to_string()))?;
        let roster = self.deps.late.fleet()?.roster();
        if manifest.node != self.deps.node.id
            || BackupOrigin::of(&roster, manifest) != BackupOrigin::Member
        {
            return Err(conflict(
                "this Mac can only restore backups made by this node in its current fleet",
            ));
        }
        // A signed field ignored by this reader could change how a volume must be restored.
        let canonical = serde_json::to_vec(manifest).map_err(internal)?;
        if manifest.how == HowTaken::Unknown
            || !manifest.left_out.is_empty()
            || manifest.files.len() != manifest.disks.len() + 1
            || Some(Sha256::of(&canonical)) != kept.digest
        {
            return Err(conflict(
                "this Mac cannot restore an incomplete or unknown backup format",
            ));
        }
        let efi = manifest
            .disks
            .keys()
            .find_map(|name| EfiStore::from_disk(name));
        let efi = efi.ok_or_else(|| conflict("the Mac backup has no EFI variables"))?;
        mac_efi(Some(efi))?;
        if manifest.disks.len() < 2
            || manifest.disks.iter().any(|(name, disk)| {
                disk.image.is_some()
                    || (name != efi.disk()
                        && (disk.size == 0 || !disk.size.is_multiple_of(1 << 30)))
            })
        {
            return Err(conflict(
                "this Mac requires whole raw guest disks without a base image",
            ));
        }
        signed_efi(manifest, Some(efi))
    }

    fn door(&self, recipient: &str, backup: BackupId) -> Result<Door, Problem> {
        let now = self.deps.clock.now();
        let mut doors = lock(&self.doors);
        doors.retain(|_, door| door.until > now);
        let door = doors.get(recipient).filter(|door| door.backup == backup);
        door.cloned().ok_or_else(|| {
            conflict(
                "this node does not have the key any more to which that of the backup was sent",
            )
            .with_hint("begin the restore again")
        })
    }

    /// A node that is taken over later must not read what is backed up from now on.
    async fn end_series(&self, root: &Name, keeper: Arc<Keeper>, series: SeriesDir) {
        let row = SeriesRow::key_of(series.vm, root);
        let forgotten = self.deps.store.write(move |tx| {
            let known = tx.get::<SeriesRow>(&row)?;
            match known.filter(|known| known.record.series == series.series) {
                Some(_) => tx.delete::<SeriesRow>(&row, Expect::Any),
                None => Ok(()),
            }
        });
        if let Err(error) = forgotten.await {
            tracing::warn!(vm = %series.vm, %error, "a key goes on being used that this node has seen");
        }
        // Restoring from a disk that can only be read has to work as well.
        if let Err(problem) = blocking(move || Ok(keeper.end_series(&series)?)).await {
            tracing::warn!(vm = %series.vm, %problem, "cannot mark a key as used up");
        }
    }

    /// Waits until nobody else uses the backups of the VM. The file is closed when that may change.
    async fn lock(
        &self,
        keeper: &Arc<Keeper>,
        vm: &SeriesDir,
        lock: fn(&Keeper, &SeriesDir) -> Result<Option<File>, KeeperError>,
        patience: Duration,
    ) -> Result<Option<File>, Problem> {
        let started = Instant::now();
        loop {
            let (keeper, vm) = (keeper.clone(), *vm);
            match tokio::task::spawn_blocking(move || lock(&keeper, &vm)).await {
                Ok(Err(KeeperError::Busy))
                    if started.elapsed() < patience && !self.deps.late.is_leaving() =>
                {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok(locked) => return Ok(locked?),
                Err(error) => return Err(internal(error)),
            }
        }
    }
}

/// How many bytes the backup may take.
fn room(keeper: &Keeper, dir: &SeriesDir, root: &BackupRoot, disks: u64) -> Result<u64, Problem> {
    let used = keeper.used(dir, root.size_gib.is_some())?;
    let of_vm = disks.saturating_mul(u64::from(root.per_vm));
    let of_vm = of_vm.saturating_sub(used.vm);
    let of_all = root.size_gib.map(|size| size.0 << 30);
    let of_all = of_all.map(|size| size.saturating_sub(used.all));
    let (left, which) = match of_all {
        Some(of_all) if of_all < of_vm => (of_all, "all backups together take all the room"),
        _ => (of_vm, "the backups of the VM take all the room"),
    };
    if left == 0 {
        let detail = format!("{which} that {} has for them", root.path);
        return Err(conflict(detail)
            .with_hint("delete old ones, or raise the limits of the directory on its node"));
    }
    Ok(left)
}

#[async_trait]
impl BackupService for Backups {
    async fn choose_root(&self, wanted: WantedBackup<'_>) -> Result<Name, Problem> {
        let WantedBackup {
            root,
            vm,
            project,
            pools,
            size,
            same_disk,
        } = wanted;
        let roots = &self.deps.config.backup_roots;
        let name = match root {
            Some(root) => root.clone(),
            None => match roots.keys().collect::<Vec<_>>().as_slice() {
                [only] => (*only).clone(),
                [] => {
                    return Err(conflict("this node has no directory for backups").with_hint(
                        "name one in its node.toml: backupRoots.<name>.path = \"/mnt/usb/roost\"",
                    ));
                }
                several => {
                    let several: Vec<_> = several.iter().map(ToString::to_string).collect();
                    let detail = format!("say into which one: {}", several.join(", "));
                    return Err(Problem::new(ProblemCode::Invalid, detail));
                }
            },
        };
        self.recipients(project).await?;
        // Without its disk, a directory seems to be on that of the host.
        self.keeper_to_read(&name).await?;
        let path = PathBuf::from(self.root(&name)?.path);
        let paths = self.deps.host.paths().clone();
        let pools: Vec<_> = pools.to_vec();
        let (shown, here) = (name.clone(), path.clone());
        blocking(move || {
            if same_disk {
                return Ok(());
            }
            let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
            let disks = Disks::of_this_node().map_err(internal)?;
            let target = disks.below(&real(&here));
            let shared = pools.into_iter().find(|pool| {
                let pool = paths.pool(&PoolId(pool.clone()));
                !disks.below(&real(&pool)).is_disjoint(&target)
            });
            match shared {
                #[cfg(target_os = "macos")]
                Some(pool) => Err(conflict(format!(
                    "{shown} and storage pool {pool} could share physical storage on this Mac, \
                     so the VM and its backup could be lost together"
                ))
                .with_hint("allow this risk explicitly with --same-disk")),
                #[cfg(not(target_os = "macos"))]
                Some(pool) => Err(conflict(format!(
                    "{shown} is on the same disk as the storage pool {pool}, so the VM and its \
                     backup would be lost together"
                ))
                .with_hint("choose another disk, or allow it with --same-disk")),
                None => Ok(()),
            }
        })
        .await?;
        let (keeper, limits) = (self.keeper(&name).await?, self.root(&name)?);
        let any = self.own_dir(vm, SeriesId::new(self.deps.clock.now(), [0; 10]))?;
        blocking(move || room(&keeper, &any, &limits, size.0 << 30)).await?;
        Ok(name)
    }

    async fn take(&self, backup: TakeBackup) -> Result<(), Problem> {
        if self.mac() {
            mac_efi(backup.expected_efi)?;
        }
        let keeper = self.keeper(&backup.root).await?;
        let writing = self.series(&backup, keeper, self.deps.clock.now()).await?;
        let id = backup.id;
        let held = self.lock(&writing.keeper, &writing.dir, Keeper::change, SHORT);
        let held = held.await?;
        let writing = blocking(move || {
            let _held = held;
            let key = writing.new_key.as_deref();
            writing.keeper.begin(&writing.dir, id, key)?;
            Ok(writing)
        })
        .await?;
        let row = writing.row.clone();
        let named = NameRow {
            vm: backup.vm,
            name: backup.definition.name.clone(),
            project: backup.project.clone(),
        };
        let stored = self.deps.store.write(move |tx| {
            tx.put(&row, Expect::Any)?;
            tx.put(&named, Expect::Any)
        });
        stored.await?;
        self.write(backup, writing).await
    }

    async fn finish(&self, root: &Name, vm: VmId, backup: BackupId) -> Result<(), Problem> {
        let keeper = self.keeper(root).await?;
        let now = self.deps.clock.now();
        let days = u64::from(self.root(root)?.min_age_days);
        let any = self.own_dir(vm, SeriesId::new(now, [0; 10]))?;
        let paths = self.deps.host.paths();
        let new = new_memory_file(paths, vm, root);
        let memory = memory_file(paths, vm, root);
        let held = self.lock(&keeper, &any, Keeper::change, LONG).await?;
        let late = self.deps.late.clone();
        blocking(move || {
            let _held = held;
            let Some(series) = keeper.unfinished(&any, backup)? else {
                return Ok(keeper.finished(&any, backup, &|| late.is_leaving())?);
            };
            let bytes = read_memory(&new).filter(|new| new.series == series.series);
            let bytes = bytes.map_or(0, |new| new.bytes);
            let stays_until = now.after(Millis(days * DAY));
            let leaving = || late.is_leaving();
            match keeper.finish(&series, backup, now, stays_until, bytes, &leaving) {
                Ok(()) => {
                    // The next backup reads everything if this fails, and that is all.
                    let _ = std::fs::rename(&new, &memory);
                    if let Err(error) = keeper.sweep(&series) {
                        tracing::warn!(%vm, %error, "pieces stay in the store that no backup needs");
                    }
                    Ok(())
                }
                Err(KeeperError::Leaving) => Err(KeeperError::Leaving.into()),
                Err(error) => {
                    // It may be a piece of an earlier backup, which no later one may count on.
                    let _ = std::fs::remove_file(&memory);
                    Err(error.into())
                }
            }
        })
        .await
    }

    async fn give_up(&self, root: &Name, vm: VmId, backup: BackupId) {
        let given_up = async {
            let keeper = self.keeper(root).await?;
            let any = self.own_dir(vm, SeriesId::new(self.deps.clock.now(), [0; 10]))?;
            let new = new_memory_file(self.deps.host.paths(), vm, root);
            let held = self.lock(&keeper, &any, Keeper::change, SHORT).await?;
            blocking(move || {
                let _held = held;
                let _ = std::fs::remove_file(new);
                if let Some(series) = keeper.unfinished(&any, backup)? {
                    keeper.give_up(&series, backup)?;
                }
                Ok(())
            })
            .await
        };
        if let Err(problem) = given_up.await {
            // The next backup of the VM removes it.
            tracing::warn!(%vm, %backup, %problem, "a part of a backup stays in the store");
        }
    }

    async fn list(&self) -> Result<(Vec<Backup>, Vec<String>), Problem> {
        let (keepers, mut problems) = self.keepers().await?;
        let mut backups = Vec::new();
        for (name, keeper) in keepers {
            match blocking(move || Ok(keeper.list()?)).await {
                Ok(all) => {
                    for kept in &all {
                        backups.push(self.view(&name, kept).await?);
                    }
                }
                Err(problem) => problems.push(format!("backups in {name}: {}", problem.detail)),
            }
        }
        backups.sort_by_key(|backup| (backup.vm, backup.taken_at, backup.number, backup.id));
        Ok((backups, problems))
    }

    async fn target(&self, backup: BackupId) -> Result<Target, Problem> {
        let (_, _, kept) = self.find(backup, None).await?;
        self.target_of(&kept)
    }

    async fn backup(&self, permit: &Permit) -> Result<Backup, Problem> {
        let (root, _, kept) = self.permitted(permit, None).await?;
        self.view(&root, &kept).await
    }

    async fn open(&self, permit: &Permit) -> Result<OpenedBackup, Problem> {
        permit.require(ops::BACKUP_OPEN.spec.id)?;
        let id = permit.backup_id()?;
        let (root, keeper, kept) = self.permitted(permit, None).await?;
        let backup = self.view(&root, &kept).await?;
        let sealed = blocking(move || {
            let manifest = kept
                .checked()
                .map_err(|error| conflict(error.to_string()))?;
            Ok(keeper.sealed(&kept, manifest)?)
        })
        .await?;
        let made = self.encrypt("making a key", &["new-key"], &[]).await?;
        let mut lines = str::from_utf8(&made).map_err(internal)?.lines();
        let (Some(secret), Some(recipient)) = (lines.next(), lines.next()) else {
            return Err(internal("no key was made"));
        };
        let door = BackupDoor {
            backup: id,
            recipient: recipient.to_owned(),
            not_after: self.deps.clock.now().after(DOOR_OPEN),
        };
        let signed = Signed::sign(&door, &*self.deps.node.signer).map_err(internal)?;
        let door = Door {
            backup: id,
            manifest: Sha256::of(&sealed.manifest),
            until: door.not_after,
            secret: Secret(secret.to_owned()),
            key: None,
        };
        lock(&self.doors).insert(recipient.to_owned(), door);
        Ok(OpenedBackup {
            backup,
            manifest: Bytes64(sealed.manifest),
            signature: Bytes64(sealed.signature),
            key: Bytes64(sealed.key),
            definition: Bytes64(sealed.definition),
            door: signed,
        })
    }

    async fn delete(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require(ops::BACKUP_DELETE.spec.id)?;
        let (root, keeper, kept) = self.permitted(permit, None).await?;
        let stays_until = self.stays_until(&root, &kept)?;
        let now = self.deps.clock.now();
        if stays_until > now {
            let days = (stays_until.0 - now.0).div_ceil(DAY);
            return Err(conflict(format!(
                "nobody can delete this backup for another {days} days"
            ))
            .with_hint("its node keeps every backup for minAgeDays of its directory"));
        }
        let held = self.lock(&keeper, &kept.series, Keeper::change, SHORT);
        let held = held.await?;
        blocking(move || {
            let _held = held;
            Ok(keeper.delete(&kept)?)
        })
        .await
    }

    async fn check_access(
        &self,
        permit: &Permit,
        access: &BackupAccess,
    ) -> Result<Backup, Problem> {
        let (backup, kept) = self.checked_access(permit, access).await?;
        self.check_restore_efi(&kept).await?;
        Ok(backup)
    }

    async fn checked_mac_efi_bytes(
        &self,
        permit: &Permit,
        access: &BackupAccess,
    ) -> Result<u64, Problem> {
        let (_, kept) = self.checked_access(permit, access).await?;
        Ok(self.mac_efi_store(&kept)?.bytes())
    }

    async fn accept_key(&self, permit: &Permit, access: BackupAccess) -> Result<Backup, Problem> {
        let (backup, kept) = self.checked_access(permit, &access).await?;
        self.check_restore_efi(&kept).await?;
        match lock(&self.doors).get_mut(&access.door) {
            Some(door) if door.key.is_none() => door.key = Some(access.key.0),
            // The same request again, and what becomes of the first decides about the key.
            _ => return Err(conflict("a restore with this key has begun already")),
        }
        Ok(backup)
    }

    fn forget_key(&self, door: &str) {
        lock(&self.doors).remove(door);
    }

    async fn fill(&self, volumes: FillVolumes) -> Result<(), Problem> {
        let door = self.door(&volumes.door, volumes.backup)?;
        let Some(key) = door.key else {
            return Err(conflict("nobody sent the key of the backup"));
        };
        let (root, keeper, kept) = self.find(volumes.backup, Some(door.manifest)).await?;
        let efi = if self.mac() {
            let expected = mac_efi(volumes.expected_efi)?;
            if self.mac_efi_store(&kept)? != expected {
                return Err(conflict(
                    "the signed EFI variable store does not match the pinned Mac firmware",
                ));
            }
            expected
        } else {
            let manifest = kept
                .checked()
                .map_err(|error| conflict(error.to_string()))?;
            signed_efi(manifest, volumes.expected_efi)?
        };
        let held = self.lock(&keeper, &kept.series, Keeper::hold, LONG).await?;
        let (series, here) = (kept.series, keeper.clone());
        let mut lists = blocking(move || {
            let manifest = kept
                .checked()
                .map_err(|error| conflict(error.to_string()))?;
            Ok(here.lists_of(&kept, manifest)?)
        })
        .await?;
        let mut disks: Vec<(PieceList, bool)> = Vec::new();
        let mut ids = Vec::new();
        for (name, volume) in &volumes.disks {
            let list = lists.remove(name.as_str());
            let missing = || conflict(format!("the backup has no disk {name}"));
            disks.push((list.ok_or_else(missing)?, false));
            ids.push(*volume);
        }
        let nvram = lists
            .remove(efi.disk())
            .ok_or_else(|| conflict("missing EFI variable list"))?;
        disks.push((nvram, true));
        ids.push(volumes.nvram);
        if let Some(name) = lists.keys().next() {
            return Err(conflict(format!(
                "the VM has no disk {name}, which the backup has"
            )));
        }
        let mut copies = Vec::new();
        if self.deps.config.backup_roots.len() > 1 {
            for (name, other) in self.keepers().await?.0 {
                if name != root {
                    copies.push(other);
                }
            }
        }
        self.end_series(&root, keeper.clone(), series).await;
        let stream = self.archive(volumes.vm, ArchiveKind::Write, ids).await?;
        let late = self.deps.late.clone();
        blocking(move || {
            let _held = held;
            let filling = Filling {
                keeper: &keeper,
                copies: &copies,
                series: &series,
                disks,
                door: door.secret,
                key,
                leaving: &|| late.is_leaving(),
            };
            Ok(filling.run(stream)?)
        })
        .await
    }
}
