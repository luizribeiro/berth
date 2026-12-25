//! Pools, images and volumes. The account of a VM can write its volumes, so nothing here ever reads
//! what is inside one.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

use berth_privd_proto::{
    AdmitImage, HostMode, HostRefusal, HostReply, HostResult, LaunchResourceKind, MAX_SEED, PoolId,
    RefusalKind, RenderedLaunch, StorageRequest, VolumeFormat, VolumeOp, VolumeReply,
};
use berth_types::{GiB, ImageFormat, Name, Sha256, VmId, VolumeId};
use rustix::fs::{Mode, OFlags, ResolveFlags, SeekFrom};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest as _;

use crate::{
    Executor, HostError, Paths, UnitManager,
    accounts::{self, Owner, me},
    error::Context,
    files, qcow2,
};

const RECORD_VERSION: u16 = 1;
const COPY_BUFFER: usize = 1 << 20;

/// What berth knows about a volume without opening it. Lies next to it, where only berth writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct VolumeRecord {
    v: u16,
    pub vm: Option<VmId>,
    pub purpose: Purpose,
    pub format: VolumeFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Purpose {
    Disk,
    Nvram,
    Seed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ImageRecord {
    v: u16,
    pub format: ImageFormat,
    /// In bytes.
    pub virtual_size: u64,
}

fn refuse(kind: RefusalKind, message: impl Into<String>) -> HostRefusal {
    HostRefusal::new(kind, message)
}

pub(crate) fn pools(paths: &Paths) -> Result<Vec<PoolId>, HostError> {
    let names = files::entries::<Name>(&paths.pools())?;
    Ok(names.into_iter().map(PoolId).collect())
}

fn record_path(object: &Path) -> PathBuf {
    object.with_extension("toml")
}

trait Record: Serialize + DeserializeOwned {
    fn version(&self) -> u16;
}

impl Record for VolumeRecord {
    fn version(&self) -> u16 {
        self.v
    }
}

impl Record for ImageRecord {
    fn version(&self) -> u16 {
        self.v
    }
}

fn read_record<T: Record>(object: &Path) -> Result<Option<T>, HostError> {
    let path = record_path(object);
    let Some(text) = files::read_text(&path)? else {
        return Ok(None);
    };
    let invalid = |reason| HostError::Invalid(format!("{}: {reason}", path.display()));
    let record: T = toml::from_str(&text).map_err(|error| invalid(error.to_string()))?;
    if record.version() != RECORD_VERSION {
        return Err(invalid(format!(
            "version {} is not known",
            record.version()
        )));
    }
    Ok(Some(record))
}

fn write_record<T: Record>(object: &Path, record: &T) -> Result<(), HostError> {
    let text = toml::to_string(record).map_err(|error| HostError::Invalid(error.to_string()))?;
    files::write_atomic(&record_path(object), text.as_bytes(), 0o644)
}

/// Where a volume is, in whichever pool. Its record is absent if a crash cut its creation short.
pub fn find_volume(
    paths: &Paths,
    id: &VolumeId,
) -> Result<Option<(PathBuf, Option<VolumeRecord>)>, HostError> {
    for pool in pools(paths)? {
        let path = paths.volume(&pool, id);
        let record = read_record(&path)?;
        if record.is_some() || path.symlink_metadata().is_ok() {
            return Ok(Some((path, record)));
        }
    }
    Ok(None)
}

pub fn find_image(
    paths: &Paths,
    digest: &Sha256,
) -> Result<Option<(PathBuf, ImageRecord)>, HostError> {
    for pool in pools(paths)? {
        let path = paths.image(&pool, digest);
        if let Some(record) = read_record(&path)? {
            return Ok(Some((path, record)));
        }
    }
    Ok(None)
}

fn volume_records(paths: &Paths) -> Result<Vec<(VolumeId, VolumeRecord)>, HostError> {
    let mut found = Vec::new();
    for pool in pools(paths)? {
        for id in files::entries::<VolumeId>(&paths.volumes(&pool))? {
            let record = read_record::<VolumeRecord>(&paths.volume(&pool, &id))?;
            found.extend(record.map(|record| (id, record)));
        }
    }
    Ok(found)
}

pub(crate) fn volumes_of(paths: &Paths, vm: &VmId) -> Result<Vec<VolumeId>, HostError> {
    let records = volume_records(paths)?.into_iter();
    Ok(records
        .filter(|(_, record)| record.vm == Some(*vm))
        .map(|(id, _)| id)
        .collect())
}

/// Every volume and image that a launch names must exist, belong to that VM, and be what the
/// launch says.
pub(crate) fn check_resources(paths: &Paths, launch: &RenderedLaunch) -> Result<(), HostRefusal> {
    let volume = |id: &VolumeId, purpose, format| {
        let Some((_, Some(record))) = find_volume(paths, id)? else {
            return Err(refuse(RefusalKind::Missing, format!("no volume {id}")));
        };
        if record.vm != Some(launch.vm) {
            return Err(refuse(
                RefusalKind::NotOwned,
                format!("volume {id} does not belong to VM {}", launch.vm),
            ));
        }
        if (record.purpose, record.format) != (purpose, format) {
            return Err(refuse(
                RefusalKind::Invalid,
                format!("volume {id} is not what the launch says"),
            ));
        }
        Ok(())
    };
    for resource in &launch.resources {
        match &resource.kind {
            LaunchResourceKind::Volume {
                volume: id, format, ..
            } => volume(id, Purpose::Disk, *format)?,
            LaunchResourceKind::Nvram { volume: id } => {
                volume(id, Purpose::Nvram, VolumeFormat::Raw)?;
            }
            LaunchResourceKind::Seed { volume: id } => {
                volume(id, Purpose::Seed, VolumeFormat::Raw)?;
            }
            LaunchResourceKind::Image { digest, format } => match find_image(paths, digest)? {
                Some((_, record)) if record.format == *format => {}
                Some(_) => {
                    return Err(refuse(
                        RefusalKind::Invalid,
                        format!("image {digest} has another format"),
                    ));
                }
                None => return Err(refuse(RefusalKind::Missing, format!("no image {digest}"))),
            },
            LaunchResourceKind::Kvm
            | LaunchResourceKind::FirmwareCode
            | LaunchResourceKind::Listener { .. } => {}
        }
    }
    Ok(())
}

impl<U: UnitManager> Executor<U> {
    pub(crate) fn storage(&self, request: StorageRequest) -> HostResult {
        match request {
            StorageRequest::Hello { proto } => self.hello(proto),
            StorageRequest::PutPool { pool, path } => self.put_pool(&pool, path.as_deref()),
            StorageRequest::DropPool { pool } => self.drop_pool(&pool),
            StorageRequest::Volume(op) => self.volume(op),
            StorageRequest::AdmitImage(image) => self.admit_image(&image),
            StorageRequest::RemoveImage { pool, digest } => self.remove_image(&pool, &digest),
        }
    }

    fn put_pool(&self, pool: &PoolId, path: Option<&str>) -> HostResult {
        let paths = self.paths();
        let place = paths.pool(pool);
        self.ownership.make_dir(&paths.pools(), 0o755, me())?;
        let existing = place
            .symlink_metadata()
            .ok()
            .map(|_| place.read_link().ok());
        let target = path.map(|path| self.below_a_root(path)).transpose()?;
        if existing.is_some_and(|existing| existing != target) {
            return Err(refuse(
                RefusalKind::Exists,
                format!("pool {} exists with another path", pool.0),
            ));
        }
        if let Some(target) = &target {
            for other in pools(paths)?.iter().filter(|other| *other != pool) {
                let link = paths.pool(other).read_link().unwrap_or_default();
                if link.starts_with(target) || (link != Path::new("") && target.starts_with(link)) {
                    return Err(refuse(
                        RefusalKind::Invalid,
                        format!("the path overlaps with pool {}", other.0),
                    ));
                }
            }
        }
        if let Some(target) = &target {
            self.create_below_root(target)?;
        }
        let directory = target.as_deref().unwrap_or(&place);
        self.ownership.make_dir(directory, 0o755, me())?;
        let daemon = accounts::daemon(paths)?;
        for (name, mode, owner) in [
            ("volumes", 0o700, me()),
            ("images", 0o750, for_daemon(daemon)),
            ("staging", 0o700, daemon),
        ] {
            self.ownership
                .make_dir(&directory.join(name), mode, owner)?;
        }
        if let Some(target) = &target {
            files::link_atomic(target, &place)?;
        }
        Ok(HostReply::Done)
    }

    fn root_of(&self, path: &Path) -> Result<&PathBuf, HostRefusal> {
        let plain = path.is_absolute()
            && path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        self.storage_roots
            .iter()
            .find(|root| plain && path != root.as_path() && path.starts_with(root))
            .ok_or_else(|| {
                refuse(
                    RefusalKind::Invalid,
                    format!("{} is not inside a storage root", path.display()),
                )
            })
    }

    fn below_a_root(&self, path: &str) -> Result<PathBuf, HostRefusal> {
        let path: PathBuf = Path::new(path).components().collect();
        self.root_of(&path).map(|_| path.clone())
    }

    /// One component at a time, so a link inside the root cannot lead out of it.
    fn create_below_root(&self, path: &Path) -> Result<(), HostRefusal> {
        let root = self.root_of(path)?;
        self.check_root(root)?;
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut directory =
            rustix::fs::open(root, flags, Mode::empty()).context("opening", root.display())?;
        for part in path.strip_prefix(root).unwrap_or(path).components() {
            match rustix::fs::mkdirat(&directory, part.as_os_str(), Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error).context("creating", path.display())?,
            }
            directory = rustix::fs::openat2(
                &directory,
                part.as_os_str(),
                flags,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )
            .context("opening", path.display())?;
        }
        Ok(())
    }

    /// Someone who can write to the root could swap a directory for a link to anywhere.
    fn check_root(&self, root: &Path) -> Result<(), HostRefusal> {
        let metadata = root.metadata().context("reading", root.display())?;
        let foreign_writers = match self.paths().mode() {
            HostMode::User => 0o002,
            HostMode::System => 0o022,
        };
        if metadata.uid() != me().uid || metadata.mode() & foreign_writers != 0 {
            return Err(refuse(
                RefusalKind::NotOwned,
                format!("others can write to the storage root {}", root.display()),
            ));
        }
        Ok(())
    }

    fn drop_pool(&self, pool: &PoolId) -> HostResult {
        let place = self.paths().pool(pool);
        if place.symlink_metadata().is_err() {
            return Err(self.no_pool(pool));
        }
        let paths = self.paths();
        let parts = [paths.volumes(pool), paths.images(pool), paths.staging(pool)];
        for part in &parts {
            // What a crash left half written has a hidden name.
            if !files::entries::<Entry>(part)?.is_empty() {
                return Err(refuse(
                    RefusalKind::Busy,
                    format!("pool {} is not empty", pool.0),
                ));
            }
        }
        for part in &parts {
            files::remove_tree(part)?;
        }
        if place.read_link().is_ok() {
            files::remove_file(&place)?;
        } else {
            files::remove_tree(&place)?;
        }
        files::sync_dir(&paths.pools())?;
        Ok(HostReply::Done)
    }

    fn no_pool(&self, pool: &PoolId) -> HostRefusal {
        refuse(RefusalKind::Missing, format!("no storage pool {}", pool.0))
    }

    fn check_pool(&self, pool: &PoolId) -> Result<(), HostRefusal> {
        if self.paths().volumes(pool).is_dir() {
            Ok(())
        } else {
            Err(self.no_pool(pool))
        }
    }

    fn volume(&self, op: VolumeOp) -> HostResult {
        match op {
            VolumeOp::CreateOverlay {
                id,
                vm,
                pool,
                base,
                size,
            } => {
                let format = VolumeFormat::Overlay { base, size };
                self.create(
                    &pool,
                    &id,
                    new_record(Some(vm), Purpose::Disk, format),
                    |file| {
                        let (_, image) = find_image(self.paths(), &base)?
                            .ok_or_else(|| HostError::Missing(format!("no image {base}")))?;
                        if size
                            .checked_bytes()
                            .is_some_and(|size| size < image.virtual_size)
                        {
                            return Err(HostError::Invalid(format!(
                                "the image needs {} bytes, more than {size} GiB",
                                image.virtual_size
                            )));
                        }
                        qcow2::write_overlay(file, &base, image.format, size)
                    },
                )
            }
            VolumeOp::CreateBlank { id, vm, pool, size } => {
                let record = new_record(vm, Purpose::Disk, VolumeFormat::Raw);
                match self.create(&pool, &id, record, |file| set_size(file, size))? {
                    HostReply::Volume(VolumeReply::Created { bytes })
                        if size.checked_bytes() != Some(bytes) =>
                    {
                        Err(refuse(
                            RefusalKind::Exists,
                            format!("volume {id} exists and has {bytes} bytes"),
                        ))
                    }
                    reply => Ok(reply),
                }
            }
            VolumeOp::CreateNvram { id, vm, pool } => {
                let record = new_record(Some(vm), Purpose::Nvram, VolumeFormat::Raw);
                self.create(&pool, &id, record, |mut file| {
                    let template = self.bundle().ovmf_vars();
                    let mut source = File::open(template).context("opening", template.display())?;
                    io::copy(&mut source, &mut file)
                        .map(|_| ())
                        .context("copying", template.display())
                })
            }
            VolumeOp::WriteSeed { id, vm, pool, iso } => {
                if iso.len() > MAX_SEED {
                    return Err(refuse(RefusalKind::Invalid, "the seed is too large"));
                }
                let record = new_record(Some(vm), Purpose::Seed, VolumeFormat::Raw);
                self.create(&pool, &id, record, |mut file| {
                    file.write_all(&iso).context("writing", "a seed")
                })
            }
            VolumeOp::Copy { from, id, vm, pool } => self.copy(&from, &id, vm, &pool),
            VolumeOp::Attach { id, vm } => {
                let _lock = accounts::lock_vm(self.paths(), &vm)?;
                let owner = accounts::vm_owner(self.paths(), &vm)?;
                self.hand_over(&id, Some(vm), owner)
            }
            VolumeOp::Detach { id, vm } => match self.known_volume(&id)? {
                (_, record) if record.vm == Some(vm) => self.hand_over(&id, None, me()),
                _ => Ok(HostReply::Volume(VolumeReply::Done)),
            },
            VolumeOp::Remove { id } => self.remove_volume(&id),
            VolumeOp::Usage { pool } => {
                self.check_pool(&pool)?;
                let path = self.paths().pool(&pool);
                let stat = rustix::fs::statvfs(&path).context("reading", path.display())?;
                let bytes = |blocks: u64| blocks.saturating_mul(stat.f_frsize);
                Ok(HostReply::Volume(VolumeReply::Usage {
                    total: bytes(stat.f_blocks),
                    used: bytes(stat.f_blocks.saturating_sub(stat.f_bfree)),
                    free: bytes(stat.f_bavail),
                }))
            }
        }
    }

    /// Fills a temporary file and renames it. The record comes last, so a volume with a record is
    /// complete, and one without is made again.
    fn create(
        &self,
        pool: &PoolId,
        id: &VolumeId,
        record: VolumeRecord,
        fill: impl FnOnce(&File) -> Result<(), HostError>,
    ) -> HostResult {
        self.check_pool(pool)?;
        let owner = match &record.vm {
            Some(vm) => accounts::vm_owner(self.paths(), vm)?,
            None => me(),
        };
        let path = self.paths().volume(pool, id);
        match find_volume(self.paths(), id)? {
            Some((_, Some(existing))) if existing != record => {
                return Err(refuse(
                    RefusalKind::Exists,
                    format!("volume {id} exists and is another one"),
                ));
            }
            // A seed is replaced, because its content follows the VM's configuration.
            Some((place, Some(_))) if record.purpose != Purpose::Seed => return created(&place),
            Some((place, _)) if place != path => {
                return Err(refuse(
                    RefusalKind::Exists,
                    format!("volume {id} exists in another pool"),
                ));
            }
            _ => {}
        }
        let temporary = files::temporary(&path)?;
        let file = files::create_new(&temporary, 0o600)?;
        let finished = fill(&file)
            .and_then(|()| file.sync_all().context("syncing", temporary.display()))
            .and_then(|()| self.finish(&file, &temporary, &path, owner, &record));
        if let Err(error) = finished {
            files::remove_file(&temporary)?;
            return Err(error.into());
        }
        created(&path)
    }

    /// Filling a volume can take minutes, in which the VM may be gone and its account belong to
    /// another one.
    fn finish(
        &self,
        file: &File,
        temporary: &Path,
        path: &Path,
        owner: Owner,
        record: &VolumeRecord,
    ) -> Result<(), HostError> {
        let _lock = record
            .vm
            .map(|vm| {
                let lock = accounts::lock_vm(self.paths(), &vm)?;
                match accounts::vm_owner(self.paths(), &vm)? == owner {
                    true => Ok(lock),
                    false => Err(HostError::Missing(format!("VM {vm} has another account"))),
                }
            })
            .transpose()?;
        self.ownership.give(file, owner, temporary)?;
        std::fs::rename(temporary, path).context("creating", path.display())?;
        write_record(path, record)
    }

    fn copy(&self, from: &VolumeId, id: &VolumeId, vm: VmId, pool: &PoolId) -> HostResult {
        let (source, record) = self.known_volume(from)?;
        self.check_unused(from, &record)?;
        let copy = new_record(Some(vm), record.purpose, record.format);
        self.create(pool, id, copy, |target| copy_bytes(&source, target))
    }

    fn known_volume(&self, id: &VolumeId) -> Result<(PathBuf, VolumeRecord), HostRefusal> {
        match find_volume(self.paths(), id)? {
            Some((path, Some(record))) => Ok((path, record)),
            _ => Err(refuse(RefusalKind::Missing, format!("no volume {id}"))),
        }
    }

    fn check_unused(&self, id: &VolumeId, record: &VolumeRecord) -> Result<(), HostRefusal> {
        match &record.vm {
            Some(vm) if !self.is_down(vm)? => Err(refuse(
                RefusalKind::Busy,
                format!("volume {id} is in use by VM {vm}"),
            )),
            _ => Ok(()),
        }
    }

    fn hand_over(&self, id: &VolumeId, vm: Option<VmId>, owner: Owner) -> HostResult {
        let (path, record) = self.known_volume(id)?;
        if record.vm == vm {
            return Ok(HostReply::Volume(VolumeReply::Done));
        }
        if vm.is_some() && record.vm.is_some() {
            return Err(refuse(
                RefusalKind::NotOwned,
                format!("volume {id} belongs to another VM"),
            ));
        }
        self.check_unused(id, &record)?;
        let file = open_volume(&path)?;
        self.ownership.give(&file, owner, &path)?;
        write_record(&path, &VolumeRecord { vm, ..record })?;
        Ok(HostReply::Volume(VolumeReply::Done))
    }

    fn remove_volume(&self, id: &VolumeId) -> HostResult {
        let Some((path, record)) = find_volume(self.paths(), id)? else {
            return Err(refuse(RefusalKind::Missing, format!("no volume {id}")));
        };
        if let Some(record) = &record {
            self.check_unused(id, record)?;
        }
        files::remove_file(&path)?;
        files::remove_file(&record_path(&path))?;
        Ok(HostReply::Volume(VolumeReply::Done))
    }

    fn admit_image(&self, image: &AdmitImage) -> HostResult {
        self.check_pool(&image.pool)?;
        let paths = self.paths();
        let place = paths.image(&image.pool, &image.sha256);
        let staging = paths.staging(&image.pool);
        let record = ImageRecord {
            v: RECORD_VERSION,
            format: image.format,
            virtual_size: image.virtual_size,
        };
        match read_record::<ImageRecord>(&place)? {
            Some(existing) if existing == record => {
                files::remove_file(&staging.join(image.staged.as_str()))?;
                return Ok(HostReply::Done);
            }
            Some(_) => {
                return Err(refuse(
                    RefusalKind::Exists,
                    format!("image {} exists with other facts", image.sha256),
                ));
            }
            None => {}
        }
        let source = files::open_beneath(&staging, image.staged.as_str())?;
        let metadata = source
            .metadata()
            .context("reading", image.staged.as_str())?;
        // A second name could belong to a file that berthd may not read itself.
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(refuse(
                RefusalKind::Invalid,
                format!("staged file {} is not a plain file", image.staged),
            ));
        }
        let temporary = files::temporary(&place)?;
        // berthd serves images to other nodes. A VM gets its own as a descriptor.
        let target = files::create_new(&temporary, 0o440)?;
        self.ownership
            .give(&target, for_daemon(accounts::daemon(paths)?), &temporary)?;
        let digest = copy_and_hash(&source, &target)
            .and_then(|digest| target.sync_all().map(|()| digest))
            .context("copying", image.staged.as_str());
        let failure = match digest {
            Ok(digest) if digest == image.sha256 => None,
            Ok(digest) => Some(refuse(
                RefusalKind::DigestMismatch,
                format!("the image has digest {digest}, not {}", image.sha256),
            )),
            Err(error) => Some(error.into()),
        };
        if let Some(failure) = failure {
            files::remove_file(&temporary)?;
            return Err(failure);
        }
        std::fs::rename(&temporary, &place).context("creating", place.display())?;
        write_record(&place, &record)?;
        files::remove_file(&staging.join(image.staged.as_str()))?;
        Ok(HostReply::Done)
    }

    fn remove_image(&self, pool: &PoolId, digest: &Sha256) -> HostResult {
        let paths = self.paths();
        let path = paths.image(pool, digest);
        if path.symlink_metadata().is_err() && !record_path(&path).exists() {
            return Err(refuse(RefusalKind::Missing, format!("no image {digest}")));
        }
        for (id, record) in volume_records(paths)? {
            if matches!(record.format, VolumeFormat::Overlay { base, .. } if base == *digest) {
                return Err(refuse(
                    RefusalKind::Busy,
                    format!("volume {id} is based on image {digest}"),
                ));
            }
        }
        files::remove_file(&record_path(&path))?;
        files::remove_file(&path)?;
        Ok(HostReply::Done)
    }
}

/// Only root changes it and only berthd reads it.
fn for_daemon(daemon: Owner) -> Owner {
    Owner {
        uid: me().uid,
        gid: daemon.gid,
    }
}

/// Anything but a hidden file.
struct Entry;

impl std::str::FromStr for Entry {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        if name.starts_with('.') {
            Err(())
        } else {
            Ok(Self)
        }
    }
}

fn new_record(vm: Option<VmId>, purpose: Purpose, format: VolumeFormat) -> VolumeRecord {
    VolumeRecord {
        v: RECORD_VERSION,
        vm,
        purpose,
        format,
    }
}

fn created(path: &Path) -> HostResult {
    let metadata = path.symlink_metadata().context("reading", path.display())?;
    Ok(HostReply::Volume(VolumeReply::Created {
        bytes: metadata.len(),
    }))
}

fn set_size(file: &File, size: GiB) -> Result<(), HostError> {
    let bytes = size
        .checked_bytes()
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| HostError::Invalid(format!("a volume cannot have {size} GiB")))?;
    file.set_len(bytes).context("sizing", "a volume")
}

fn open_volume(path: &Path) -> Result<File, HostError> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(HostError::Invalid(format!(
            "{} is no volume",
            path.display()
        )));
    };
    files::open_beneath(directory, name)
}

fn copy_and_hash(mut source: &File, mut target: &File) -> io::Result<Sha256> {
    let mut hash = sha2::Sha256::new();
    let mut buffer = vec![0; COPY_BUFFER];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            return Ok(Sha256::new(hash.finalize().into()));
        }
        hash.update(&buffer[..read]);
        target.write_all(&buffer[..read])?;
    }
}

/// Shares the blocks where the file system can, and otherwise copies all but the holes.
fn copy_bytes(source: &Path, target: &File) -> Result<(), HostError> {
    let file = open_volume(source)?;
    let copied = match rustix::fs::ioctl_ficlone(target.as_fd(), file.as_fd()) {
        Ok(()) => Ok(()),
        Err(_) => copy_extents(&file, target),
    };
    copied.context("copying", source.display())
}

fn copy_extents(source: &File, target: &File) -> io::Result<()> {
    let length = source.metadata()?.len();
    target.set_len(length)?;
    let mut position = 0;
    loop {
        let start = match rustix::fs::seek(source, SeekFrom::Data(position)) {
            Ok(start) => start,
            // Only a hole is left.
            Err(rustix::io::Errno::NXIO) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        position = rustix::fs::seek(source, SeekFrom::Hole(start))?;
        rustix::fs::seek(source, SeekFrom::Start(start))?;
        rustix::fs::seek(target, SeekFrom::Start(start))?;
        let wanted = position - start;
        if io::copy(&mut source.take(wanted), &mut &*target)? != wanted {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}
