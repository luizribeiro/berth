//! The account of a VM can write its volumes, so copies treat their contents as opaque bytes.

use std::{
    fmt::Display,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{MutexGuard, PoisonError},
};

use roost_privd_proto::{
    AdmitImage, HostMode, HostRefusal, HostReply, HostResult, LaunchResourceKind, MAX_SEED, PoolId,
    RefusalKind, RenderedLaunch, StorageRequest, VolumeFormat, VolumeOp, VolumeReply,
};
use roost_types::{GiB, ImageFormat, Incarnation, Name, Sha256, VmId, VolumeId, all_zero};
use rustix::fs::{Mode, OFlags, SeekFrom};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest as _;

use crate::{
    Executor, HostError, Paths, UnitKind, UnitManager,
    accounts::{self, Owner, me},
    config::is_plain,
    error::Context,
    files::{self, Access},
    qcow2, records,
};

const RECORD_VERSION: u16 = 1;
const COPY_BUFFER: usize = 1 << 20;
/// roostd has to get to the files that it stages.
const POOL_MODE: u32 = 0o755;
/// Says that roost made the directories next to it, which may have taken more than one attempt. Holds
/// the same as [`Paths::pool_id`].
const MARKER: &str = ".roost-pool";

/// What roost knows about a volume without opening it. Lies next to it, where only roost writes.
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

/// How many bytes a volume has. Only the VMM may look inside one that grows.
#[derive(Clone, Copy)]
enum Length {
    Fixed(u64),
    AtLeast(u64),
}

impl Length {
    fn allows(self, bytes: u64) -> bool {
        match self {
            Self::Fixed(expected) => bytes == expected,
            Self::AtLeast(least) => bytes >= least,
        }
    }
}

fn refuse(kind: RefusalKind, message: impl Into<String>) -> HostRefusal {
    HostRefusal::new(kind, message)
}

pub(crate) fn pools(paths: &Paths) -> Result<Vec<PoolId>, HostError> {
    let mut names = files::entries::<Name>(&paths.pools())?;
    // Or which one a broken disk hides would depend on the file system.
    names.sort();
    Ok(names.into_iter().map(PoolId).collect())
}

/// Fails while the disk of a pool is not mounted. What is in the pool cannot be known then.
fn check_there(paths: &Paths, pool: &PoolId) -> Result<(), HostError> {
    let (place, id) = (paths.pool(pool), paths.pool_id(pool));
    let is_link = place.is_symlink();
    if !is_link && !place.try_exists().context("reading", place.display())? {
        return Ok(());
    }
    let is_there = match files::read_text(&id)? {
        Some(id) => files::read_text(&place.join(MARKER))? == Some(id),
        // Its first attempt has not come to its end.
        None => !is_link || paths.volumes(pool).is_dir(),
    };
    if is_there {
        return Ok(());
    }
    let error = io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "its disk is not mounted; if the disk is lost for good, remove {} to give up what was on it",
            if is_link { place } else { id }.display()
        ),
    );
    Err(error).context("looking into storage pool", &pool.0)
}

fn new_pool_id() -> Result<String, HostError> {
    let mut bytes = [0; 16];
    #[cfg(target_os = "macos")]
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("making", "an id")?;
    #[cfg(not(target_os = "macos"))]
    rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())
        .context("making", "an id")?;
    Ok(format!("{:032x}\n", u128::from_be_bytes(bytes)))
}

pub(crate) fn check_all_there(paths: &Paths) -> Result<(), HostError> {
    pools(paths)?
        .iter()
        .try_for_each(|pool| check_there(paths, pool))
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

/// What the first pool has that has it. A disk that cannot be read, such as a broken one, does not
/// keep the other pools from being used. What is on it is only unknown if they do not have it.
fn search<T>(
    paths: &Paths,
    look: impl Fn(&PoolId) -> Result<Option<T>, HostError>,
) -> Result<Option<T>, HostError> {
    let mut unreadable = None;
    for pool in pools(paths)? {
        match look(&pool) {
            Ok(None) => {}
            Ok(found) => return Ok(found),
            Err(error) => unreadable = unreadable.or(Some(error)),
        }
    }
    unreadable.map_or(Ok(None), Err)
}

type Found = (PathBuf, Option<VolumeRecord>);

/// Where a volume is, in whichever pool. Its record is absent if a crash cut its creation short, or
/// if something removed it. Fails when the volume may be on a disk that is not there.
pub fn find_volume(paths: &Paths, id: &VolumeId) -> Result<Option<Found>, HostError> {
    let found = search(paths, |pool| volume_in(paths, pool, id))?;
    if found.is_none() {
        check_all_there(paths)?;
    }
    Ok(found)
}

/// Where a volume is that a launch of `vm` names. It may change hands after the launch was written,
/// so every process that opens it has to ask again.
pub fn launch_volume(
    paths: &Paths,
    vm: &VmId,
    id: &VolumeId,
    purpose: Purpose,
    format: VolumeFormat,
) -> Result<PathBuf, HostRefusal> {
    let Some((path, Some(record))) = find_volume(paths, id)? else {
        return Err(refuse(RefusalKind::Missing, format!("no volume {id}")));
    };
    if record.vm != Some(*vm) {
        return Err(refuse(
            RefusalKind::NotOwned,
            format!("volume {id} does not belong to VM {vm}"),
        ));
    }
    if record.purpose != purpose {
        return Err(refuse(
            RefusalKind::Invalid,
            format!("volume {id} was made for something else"),
        ));
    }
    if !record.format.serves(format) {
        return Err(refuse(
            RefusalKind::Invalid,
            format!("volume {id} has another format"),
        ));
    }
    Ok(path)
}

fn volume_in(paths: &Paths, pool: &PoolId, id: &VolumeId) -> Result<Option<Found>, HostError> {
    let path = paths.volume(pool, id);
    let record = read_record(&path)?;
    let is_there = record.is_some() || path.symlink_metadata().is_ok();
    Ok(is_there.then_some((path, record)))
}

pub fn find_image(
    paths: &Paths,
    digest: &Sha256,
) -> Result<Option<(PathBuf, ImageRecord)>, HostError> {
    search(paths, |pool| {
        let path = paths.image(pool, digest);
        Ok(read_record(&path)?.map(|record| (path, record)))
    })
}

struct Recorded {
    id: VolumeId,
    path: PathBuf,
    record: Result<VolumeRecord, HostError>,
}

/// Every volume of the pool that has a record. One that cannot be read says nothing about the others.
fn volumes_in(paths: &Paths, pool: &PoolId) -> Result<Vec<Recorded>, HostError> {
    let ids = files::entries::<VolumeId>(&paths.volumes(pool))?.into_iter();
    let volumes = ids.filter_map(|id| {
        let path = paths.volume(pool, &id);
        let record = read_record::<VolumeRecord>(&path).transpose()?;
        Some(Recorded { id, path, record })
    });
    Ok(volumes.collect())
}

/// Every volume and image that a launch names must exist, belong to that VM, and be what the
/// launch says.
pub(crate) fn check_resources(paths: &Paths, launch: &RenderedLaunch) -> Result<(), HostRefusal> {
    let volume = |id, purpose, format| launch_volume(paths, &launch.vm, id, purpose, format);
    for resource in &launch.resources {
        match &resource.kind {
            LaunchResourceKind::Volume {
                volume: id, format, ..
            } => {
                volume(id, Purpose::Disk, *format)?;
            }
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
            StorageRequest::CheckPool { pool, path } => {
                self.pool_target(&pool, path.as_deref())?;
                Ok(HostReply::Done)
            }
            StorageRequest::DropPool { pool } => self.drop_pool(&pool),
            StorageRequest::Volume(op) => self.volume(op),
            StorageRequest::AdmitImage(image) => self.admit_image(&image),
            StorageRequest::RemoveImage { pool, digest } => self.remove_image(&pool, &digest),
        }
    }

    /// The directory that the pool gets, if it is not in the state directory.
    fn pool_target(
        &self,
        pool: &PoolId,
        path: Option<&str>,
    ) -> Result<Option<PathBuf>, HostRefusal> {
        let paths = self.paths();
        let place = paths.pool(pool);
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
        // Or it would begin anew in the directory where its disk belongs.
        check_there(paths, pool)?;
        if let Some(target) = &target {
            let target = self.real(target);
            let overlaps = |other: &Path| other.starts_with(&target) || target.starts_with(other);
            for own in [paths.state(), paths.runtime()] {
                if overlaps(&own.canonicalize().unwrap_or_else(|_| self.real(own))) {
                    return Err(refuse(
                        RefusalKind::Invalid,
                        format!("the path overlaps with {}", own.display()),
                    ));
                }
            }
            for other in pools(paths)?.iter().filter(|other| *other != pool) {
                let link = paths.pool(other).read_link().ok();
                if link.is_some_and(|link| overlaps(&self.real(&link))) {
                    return Err(refuse(
                        RefusalKind::Invalid,
                        format!("the path overlaps with pool {}", other.0),
                    ));
                }
            }
        }
        Ok(target)
    }

    fn put_pool(&self, pool: &PoolId, path: Option<&str>) -> HostResult {
        let paths = self.paths();
        let place = paths.pool(pool);
        self.ownership.make_dir(&paths.pools(), 0o755, me())?;
        let target = self.pool_target(pool, path)?;
        let daemon = accounts::daemon(paths)?;
        let (path, directory) = match &target {
            Some(target) => (target, self.create_below_root(target, daemon)?),
            None => (&place, self.ownership.make_dir(&place, POOL_MODE, me())?),
        };
        let parts = [
            ("volumes", 0o700, me()),
            ("images", 0o750, for_daemon(daemon)),
            ("staging", 0o700, daemon),
        ];
        let marker = path.join(MARKER);
        let id = files::read_text(&marker)?.filter(|id| !id.is_empty());
        if target.is_some() && !files::exists_in(&directory, MARKER, path)? {
            for (name, ..) in &parts {
                if files::exists_in(&directory, name, path)? {
                    return Err(refuse(
                        RefusalKind::Exists,
                        format!("{} exists and is not from roost", path.join(name).display()),
                    ));
                }
            }
        }
        let id = match id {
            Some(id) => id,
            None => {
                let id = new_pool_id()?;
                files::write_atomic(&marker, id.as_bytes(), 0o644)?;
                id
            }
        };
        for other in pools(paths)?.iter().filter(|other| *other != pool) {
            if files::read_text(&paths.pool_id(other))?.as_ref() == Some(&id) {
                return Err(refuse(
                    RefusalKind::Exists,
                    format!("{} already is pool {}", path.display(), other.0),
                ));
            }
        }
        for (name, mode, owner) in parts {
            let path = path.join(name);
            let (part, _) = files::create_dir_in(&directory, Path::new(name), &path, mode)?;
            self.ownership.settle(&part, &path, mode, owner)?;
        }
        if let Some(target) = &target {
            files::link_atomic(target, &place)?;
        }
        // Not before everything else is there. From now on there may be volumes in it.
        files::write_if_changed(&paths.pool_id(pool), id.as_bytes(), 0o644)?;
        Ok(HostReply::Done)
    }

    fn root_of(&self, path: &Path) -> Result<&PathBuf, HostRefusal> {
        let plain = is_plain(path);
        self.storage_roots
            .iter()
            .find(|root| plain && path != root.as_path() && path.starts_with(root))
            .ok_or_else(|| {
                refuse(
                    RefusalKind::Invalid,
                    format!(
                        "{} is not inside one of the storageRoots in {}",
                        path.display(),
                        self.paths().node_config().display()
                    ),
                )
            })
    }

    /// Without the links that lead to a storage root. Inside of one a pool follows none.
    fn real(&self, path: &Path) -> PathBuf {
        let real = || {
            let root = self.root_of(path).ok()?;
            let rest = path.strip_prefix(root).ok()?;
            Some(root.canonicalize().ok()?.join(rest))
        };
        real().unwrap_or_else(|| path.to_owned())
    }

    fn below_a_root(&self, path: &str) -> Result<PathBuf, HostRefusal> {
        let path: PathBuf = Path::new(path).components().collect();
        self.root_of(&path).map(|_| path.clone())
    }

    /// One component at a time, so a link inside the root cannot lead out of it. Someone who can
    /// write to any of them could put a link in the place of the next one later. What exists already
    /// keeps its owner and its permissions.
    fn create_below_root(&self, path: &Path, daemon: Owner) -> Result<File, HostRefusal> {
        let root = self.root_of(path)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        for place in self.ownership.way_to(root)? {
            let directory = File::open(&place).context("opening", place.display())?;
            self.check_way(&directory, &place, daemon)?;
        }
        let mut place = root.clone();
        let mut directory = rustix::fs::open(root, flags, Mode::empty())
            .map(File::from)
            .context("opening", root.display())?;
        self.check_way(&directory, &place, daemon)?;
        for part in path.strip_prefix(root).unwrap_or(path) {
            place.push(part);
            let (next, created) =
                files::create_dir_in(&directory, Path::new(part), &place, POOL_MODE)?;
            if created {
                self.ownership.settle(&next, &place, POOL_MODE, me())?;
            }
            self.check_way(&next, &place, daemon)?;
            directory = next;
        }
        Ok(directory)
    }

    fn check_way(&self, directory: &File, path: &Path, daemon: Owner) -> Result<(), HostRefusal> {
        if !self.ownership.is_ours_alone(directory, path)? {
            return Err(refuse(
                RefusalKind::NotOwned,
                format!("others can change what is in {}", path.display()),
            ));
        }
        if !self.ownership.may_enter(daemon, directory, path)? {
            return Err(refuse(
                RefusalKind::NotOwned,
                format!("roostd may not enter {}", path.display()),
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
        check_there(paths, pool)?;
        let parts = [paths.volumes(pool), paths.images(pool), paths.staging(pool)];
        for part in &parts {
            if !files::entries::<Content>(part)?.is_empty() {
                return Err(refuse(
                    RefusalKind::Busy,
                    format!("pool {} is not empty", pool.0),
                ));
            }
        }
        for part in &parts {
            files::remove_tree(part)?;
        }
        let id = paths.pool_id(pool);
        if let Ok(target) = place.read_link() {
            // Without the link there is no pool, whatever a crash leaves of the rest.
            files::remove_file(&place)?;
            files::remove_file(&target.join(MARKER))?;
            files::remove_file(&id)?;
        } else {
            files::remove_file(&id)?;
            files::remove_tree(&place)?;
        }
        files::sync_dir(&paths.pools())?;
        Ok(HostReply::Done)
    }

    fn no_pool(&self, pool: &PoolId) -> HostRefusal {
        refuse(RefusalKind::Missing, format!("no storage pool {}", pool.0))
    }

    fn check_pool(&self, pool: &PoolId) -> Result<(), HostRefusal> {
        check_there(self.paths(), pool)?;
        if self.paths().volumes(pool).is_dir() {
            return Ok(());
        }
        Err(self.no_pool(pool))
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
                self.create_disk(
                    &pool,
                    &id,
                    size,
                    new_record(Some(vm), Purpose::Disk, format),
                    Length::AtLeast(qcow2::overlay_length(size)?),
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
                let length = blank_length(size)?;
                let fill = |file: &File| set_size(file, size, "a volume");
                self.create_disk(&pool, &id, size, record, Length::AtLeast(length), fill)
            }
            VolumeOp::Materialize {
                id,
                vm,
                pool,
                base,
                size,
            } => {
                let length = blank_length(size)?;
                let record = new_record(Some(vm), Purpose::Disk, VolumeFormat::Raw);
                self.create_disk(&pool, &id, size, record, Length::AtLeast(length), |file| {
                    materialize(self.paths(), base, length, file)
                })
            }
            VolumeOp::CreateNvram { id, vm, pool } => {
                let record = new_record(Some(vm), Purpose::Nvram, VolumeFormat::Raw);
                let template = self.bundle().ovmf_vars()?;
                let mut source = File::open(template).context("opening", template.display())?;
                let metadata = source.metadata().context("reading", template.display())?;
                let length = Length::Fixed(metadata.len());
                self.create(&pool, &id, record, length, |mut file| {
                    io::copy(&mut source, &mut file)
                        .map(|_| ())
                        .context("copying", template.display())
                })
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            VolumeOp::CreateVzNvram { id, vm, pool } if self.paths().mode() == HostMode::User => {
                use roost_types::VZ_EFI_VARIABLE_STORE_BYTES as SIZE;
                let record = new_record(Some(vm), Purpose::Nvram, VolumeFormat::Raw);
                let helper = &self.bundle().vz()?.vz;
                self.create(&pool, &id, record, Length::Fixed(SIZE), |mut file| {
                    let output = std::process::Command::new(helper)
                        .arg("efi-template")
                        .output()
                        .context("executing", helper.display())?;
                    if !output.status.success() {
                        return Err(HostError::Program {
                            program: helper.display().to_string(),
                            detail: format!(
                                "efi-template exited with {}: {}",
                                output.status,
                                String::from_utf8_lossy(&output.stderr).trim()
                            ),
                        });
                    }
                    if output.stdout.len() as u64 != SIZE {
                        return Err(HostError::Invalid(format!(
                            "VZ EFI variable store must contain {SIZE} bytes, got {}",
                            output.stdout.len()
                        )));
                    }
                    file.write_all(&output.stdout)
                        .context("writing", "VZ EFI variable store")
                })
            }
            VolumeOp::CreateVzNvram { .. } => Err(refuse(
                RefusalKind::Unsupported,
                "VZ EFI variables require an Apple Silicon macOS user instance",
            )),
            VolumeOp::WriteSeed { id, vm, pool, iso } => {
                if iso.len() > MAX_SEED {
                    return Err(refuse(RefusalKind::Invalid, "the seed is too large"));
                }
                let record = new_record(Some(vm), Purpose::Seed, VolumeFormat::Raw);
                let length = Length::Fixed(iso.len() as u64);
                self.create(&pool, &id, record, length, |mut file| {
                    file.write_all(&iso).context("writing", "a seed")
                })
            }
            VolumeOp::Copy { from, id, vm, pool } => self.copy(&from, &id, vm, &pool),
            VolumeOp::Attach { id, vm } => {
                let _lock = accounts::lock_vm(self.paths(), &vm)?;
                let owner = accounts::vm_owner(self.paths(), &vm)?;
                self.hand_over(&id, Some(vm), owner)
            }
            VolumeOp::Grow { id, size } => self.grow(&id, size),
            VolumeOp::Detach { id, vm } => {
                let _lock = accounts::lock_vm_if_known(self.paths(), &vm)?;
                match self.known_volume(&id)? {
                    (_, record) if record.vm == Some(vm) => self.hand_over(&id, None, me()),
                    _ => Ok(HostReply::Volume(VolumeReply::Done)),
                }
            }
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

    /// Whoever asks again for a disk that exists may want a larger one by now.
    fn create_disk(
        &self,
        pool: &PoolId,
        id: &VolumeId,
        size: GiB,
        record: VolumeRecord,
        length: Length,
        fill: impl FnOnce(&File) -> Result<(), HostError>,
    ) -> HostResult {
        self.create(pool, id, record, length, fill)?;
        self.grow(id, size)?;
        created(&self.paths().volume(pool, id))
    }

    fn create(
        &self,
        pool: &PoolId,
        id: &VolumeId,
        record: VolumeRecord,
        length: Length,
        fill: impl FnOnce(&File) -> Result<(), HostError>,
    ) -> HostResult {
        self.create_with(pool, id, record, length, |temporary| {
            let file = files::create_new(temporary, 0o600)?;
            fill(&file)?;
            Ok(file)
        })
    }

    /// Fills a temporary file and renames it, so a file with its final name is complete. The record
    /// comes last. A volume that has none may hold the data of a guest all the same, and gets its
    /// record back.
    fn create_with(
        &self,
        pool: &PoolId,
        id: &VolumeId,
        record: VolumeRecord,
        length: Length,
        prepare: impl FnOnce(&Path) -> Result<File, HostError>,
    ) -> HostResult {
        self.check_pool(pool)?;
        let owner = match &record.vm {
            Some(vm) => accounts::vm_owner(self.paths(), vm)?,
            None => me(),
        };
        let path = self.paths().volume(pool, id);
        let mut existing = volume_in(self.paths(), pool, id)?;
        if existing.is_none() {
            // One disk that is not there or is broken does not keep the other pools from being used.
            existing = find_volume(self.paths(), id).unwrap_or_default();
        }
        match existing {
            Some((_, Some(existing))) if !is_same(&existing, &record) => {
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
            Some((_, None)) if record.purpose != Purpose::Seed => {
                return self.record_again(id, &path, owner, &record, length);
            }
            _ => {}
        }
        let temporary = files::temporary(&path)?;
        let finished = prepare(&temporary).and_then(|file| {
            file.sync_all().context("syncing", temporary.display())?;
            self.finish(&file, &temporary, &path, owner, &record)
        });
        if let Err(error) = finished {
            files::remove_file(&temporary)?;
            return Err(error.into());
        }
        created(&path)
    }

    fn record_again(
        &self,
        id: &VolumeId,
        path: &Path,
        owner: Owner,
        record: &VolumeRecord,
        length: Length,
    ) -> HostResult {
        let _lock = self.lock_owner(owner, record)?;
        let metadata = path.symlink_metadata().context("reading", path.display())?;
        let is_that_volume = metadata.is_file()
            && length.allows(metadata.len())
            && self.ownership.is_owner(owner, &metadata);
        if !is_that_volume {
            return Err(refuse(
                RefusalKind::Exists,
                format!(
                    "{} has no record and is not what volume {id} should be, so it is left alone",
                    path.display()
                ),
            ));
        }
        write_record(path, record)?;
        created(path)
    }

    /// Filling a volume can take minutes, in which the VM may be gone and its account belong to
    /// another one.
    fn lock_owner(&self, owner: Owner, record: &VolumeRecord) -> Result<Option<File>, HostError> {
        let lock = |vm| {
            let lock = accounts::lock_vm(self.paths(), &vm)?;
            match accounts::vm_owner(self.paths(), &vm)? == owner {
                true => Ok(lock),
                false => Err(HostError::Missing(format!("VM {vm} has another account"))),
            }
        };
        record.vm.map(lock).transpose()
    }

    fn finish(
        &self,
        file: &File,
        temporary: &Path,
        path: &Path,
        owner: Owner,
        record: &VolumeRecord,
    ) -> Result<(), HostError> {
        let _lock = self.lock_owner(owner, record)?;
        self.ownership.give(file, owner, temporary)?;
        std::fs::rename(temporary, path).context("creating", path.display())?;
        write_record(path, record)
    }

    fn copy(&self, from: &VolumeId, id: &VolumeId, vm: VmId, pool: &PoolId) -> HostResult {
        // Whoever repeats the request does not know that it was done. Since then the source may have
        // been used again, or removed.
        if let Some((path, Some(done))) = volume_in(self.paths(), pool, id)?
            && done.vm == Some(vm)
        {
            return created(&path);
        }
        let (source, record) = self.known_volume(from)?;
        let last_run = self.check_unused(from, &record)?;
        let copy = new_record(Some(vm), record.purpose, record.format);
        let length = match record.format {
            VolumeFormat::Raw => {
                let metadata = source.symlink_metadata();
                Length::Fixed(metadata.context("reading", source.display())?.len())
            }
            VolumeFormat::Overlay { size, .. } => Length::AtLeast(qcow2::overlay_length(size)?),
        };
        self.create_with(pool, id, copy, length, |temporary| {
            let target = copy_bytes(&source, temporary)?;
            // A lock would have kept the owner from starting for as long as the copy took.
            if self.check_unused(from, &record)? == last_run {
                Ok(target)
            } else {
                Err(HostError::Busy(format!(
                    "the VM of volume {from} ran while it was copied"
                )))
            }
        })
    }

    fn known_volume(&self, id: &VolumeId) -> Result<(PathBuf, VolumeRecord), HostRefusal> {
        match find_volume(self.paths(), id)? {
            Some((path, Some(record))) => Ok((path, record)),
            _ => Err(refuse(RefusalKind::Missing, format!("no volume {id}"))),
        }
    }

    /// Which run of its VM was the last. Only the lock of the VM keeps the volume unused.
    fn check_unused(
        &self,
        id: &VolumeId,
        record: &VolumeRecord,
    ) -> Result<Option<Incarnation>, HostError> {
        let Some(vm) = &record.vm else {
            return Ok(None);
        };
        // In this order, or a run could begin and end unnoticed between the two.
        let last_run = records::read_start(self.paths(), vm)?.map(|start| start.incarnation);
        self.check_down(id, record)?;
        Ok(last_run)
    }

    fn check_down(&self, id: &VolumeId, record: &VolumeRecord) -> Result<(), HostError> {
        match &record.vm {
            Some(vm) if !self.is_down(vm)? => {
                Err(HostError::Busy(format!("volume {id} by VM {vm}")))
            }
            _ => Ok(()),
        }
    }

    /// Also waits for the helpers of the VM. They have its account, so a VMM could have passed them an
    /// open volume.
    fn check_let_go(&self, id: &VolumeId, record: &VolumeRecord) -> Result<(), HostError> {
        self.check_down(id, record)?;
        for (vm, kind) in record
            .vm
            .iter()
            .flat_map(|vm| UnitKind::ALL.map(|kind| (vm, kind)))
        {
            if !self.is_unit_down(vm, kind)? {
                // systemd stops it only once it is up, and tries one that cannot start for ever.
                self.units().stop(&kind.name(self.paths(), vm))?;
                return Err(HostError::Busy(format!(
                    "volume {id} by the helpers of VM {vm}"
                )));
            }
        }
        Ok(())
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
        self.check_let_go(id, &record)?;
        let file = open_volume(&path, Access::Read)?;
        self.ownership.give(&file, owner, &path)?;
        let _turn = self.record_turn();
        // It may have grown since.
        let (_, record) = self.known_volume(id)?;
        write_record(&path, &VolumeRecord { vm, ..record })?;
        Ok(HostReply::Volume(VolumeReply::Done))
    }

    /// Never opens an overlay, see [`VolumeOp::Grow`].
    fn grow(&self, id: &VolumeId, size: GiB) -> HostResult {
        let _turn = self.record_turn();
        let (path, record) = self.known_volume(id)?;
        if record.purpose != Purpose::Disk {
            let message = format!("volume {id} is no disk");
            return Err(refuse(RefusalKind::Invalid, message));
        }
        match record.format {
            VolumeFormat::Raw => {
                let file = open_volume(&path, Access::Read)?;
                let metadata = file.metadata().context("reading", path.display())?;
                // Every change of a VM asks for this again, also for volumes that nobody may write.
                if metadata.len() < blank_length(size)? {
                    let file = open_volume(&path, Access::Write)?;
                    set_size(&file, size, path.display())?;
                    file.sync_all().context("growing", path.display())?;
                }
            }
            VolumeFormat::Overlay { base, size: before } if before < size => {
                qcow2::overlay_length(size)?;
                let format = VolumeFormat::Overlay { base, size };
                write_record(&path, &VolumeRecord { format, ..record })?;
            }
            VolumeFormat::Overlay { .. } => {}
        }
        Ok(HostReply::Volume(VolumeReply::Done))
    }

    /// For whoever writes to a volume or its record what follows from what it read there.
    fn record_turn(&self) -> MutexGuard<'_, ()> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remove_volume(&self, id: &VolumeId) -> HostResult {
        let Some((path, record)) = find_volume(self.paths(), id)? else {
            return Err(refuse(RefusalKind::Missing, format!("no volume {id}")));
        };
        let owner = record.and_then(|record| record.vm);
        let _lock = owner
            .map(|vm| accounts::lock_vm_if_known(self.paths(), &vm))
            .transpose()?;
        if let Some(record) = &record {
            self.check_let_go(id, record)?;
        }
        files::remove_file(&path)?;
        files::remove_file(&record_path(&path))?;
        Ok(HostReply::Volume(VolumeReply::Done))
    }

    pub(crate) fn volume_of(&self, vm: &VmId) -> Result<Option<VolumeId>, HostError> {
        let owner = accounts::vm_owner(self.paths(), vm).ok();
        let is_owner = |path: &Path| {
            let metadata = path.symlink_metadata();
            // One user owns the volumes of all VMs, and has no account that somebody could get.
            self.paths().mode() == HostMode::System
                && (owner.zip(metadata.ok()))
                    .is_some_and(|(owner, metadata)| self.ownership.is_owner(owner, &metadata))
        };
        let is_its = |volume: &Recorded| match &volume.record {
            Ok(record) => record.vm == Some(*vm),
            Err(_) => is_owner(&volume.path),
        };
        // No other VM gets this account before all disks can be read again.
        let mut volumes = pools(self.paths())?
            .into_iter()
            .filter_map(|pool| volumes_in(self.paths(), &pool).ok())
            .flatten();
        Ok(volumes.find(is_its).map(|volume| volume.id))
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
        let source = files::open_beneath(&staging, image.staged.as_str(), Access::Read)?;
        let metadata = source
            .metadata()
            .context("reading", image.staged.as_str())?;
        // A second name could belong to a file that roostd may not read itself.
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(refuse(
                RefusalKind::Invalid,
                format!("staged file {} is not a plain file", image.staged),
            ));
        }
        let temporary = files::temporary(&place)?;
        // roostd serves images to other nodes. A VM gets its own as a descriptor.
        let target = files::create_new(&temporary, 0o440)?;
        self.ownership
            .give(&target, for_daemon(accounts::daemon(paths)?), &temporary)?;
        let digest = copy_and_hash(&source, &target, image.format)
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
        check_all_there(paths)?;
        for pool in pools(paths)? {
            for Recorded { id, record, .. } in volumes_in(paths, &pool)? {
                let record = record.map_err(|error| {
                    let reason =
                        format!("nobody knows whether volume {id} needs the image: {error}");
                    refuse(RefusalKind::Busy, reason)
                })?;
                if matches!(record.format, VolumeFormat::Overlay { base, .. } if base == *digest) {
                    return Err(refuse(
                        RefusalKind::Busy,
                        format!("volume {id} is based on image {digest}"),
                    ));
                }
            }
        }
        files::remove_file(&record_path(&path))?;
        files::remove_file(&path)?;
        Ok(HostReply::Done)
    }
}

/// Only root changes it and only roostd reads it.
fn for_daemon(daemon: Owner) -> Owner {
    Owner {
        uid: me().uid,
        gid: daemon.gid,
    }
}

/// Anything but what a crash left half written.
struct Content;

impl std::str::FromStr for Content {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        if files::is_temporary(name) {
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

/// Whether a volume is what somebody wants to make. It can have another size, because it may have
/// grown after it was made.
fn is_same(existing: &VolumeRecord, wanted: &VolumeRecord) -> bool {
    let base = |record: &VolumeRecord| match record.format {
        VolumeFormat::Raw => None,
        VolumeFormat::Overlay { base, .. } => Some(base),
    };
    let what = |record: &VolumeRecord| (record.v, record.vm, record.purpose, base(record));
    what(existing) == what(wanted)
}

fn created(path: &Path) -> HostResult {
    let metadata = path.symlink_metadata().context("reading", path.display())?;
    Ok(HostReply::Volume(VolumeReply::Created {
        bytes: metadata.len(),
    }))
}

fn blank_length(size: GiB) -> Result<u64, HostError> {
    size.checked_bytes()
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| HostError::Invalid(format!("a volume cannot have {size} GiB")))
}

fn set_size(file: &File, size: GiB, what: impl Display) -> Result<(), HostError> {
    file.set_len(blank_length(size)?)
        .map_err(|source| HostError::Io {
            context: format!("making {what} {size} GiB large"),
            source,
        })
}

fn open_volume(path: &Path, access: Access) -> Result<File, HostError> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(HostError::Invalid(format!(
            "{} is no volume",
            path.display()
        )));
    };
    files::open_beneath(directory, name, access)
}

fn copy_and_hash(mut source: &File, mut target: &File, format: ImageFormat) -> io::Result<Sha256> {
    let mut hash = sha2::Sha256::new();
    let mut buffer = vec![0; COPY_BUFFER];
    let mut offset = 0;
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            if format == ImageFormat::Raw {
                target.set_len(offset)?;
            }
            return Ok(Sha256::new(hash.finalize().into()));
        }
        let bytes = &buffer[..read];
        hash.update(bytes);
        if format == ImageFormat::Raw {
            write_sparse_blocks(target, offset, bytes)?;
            offset += read as u64;
        } else {
            target.write_all(bytes)?;
        }
    }
}

/// Shares the blocks where the file system can, and otherwise copies all but the holes.
fn copy_bytes(source: &Path, temporary: &Path) -> Result<File, HostError> {
    let file = open_volume(source, Access::Read)?;
    #[cfg(target_os = "macos")]
    if let Some(target) = clone_volume(&file, temporary)? {
        return Ok(target);
    }
    let target = files::create_new(temporary, 0o600)?;
    copy_file(&file, &target).context("copying", source.display())?;
    Ok(target)
}

#[cfg(target_os = "macos")]
fn clone_volume(source: &File, temporary: &Path) -> Result<Option<File>, HostError> {
    use rustix::{
        fs::{CWD, CloneFlags, fclonefileat},
        io::Errno,
    };

    // fclonefileat inherits permissions and can recursively clone a directory.
    let metadata = source.metadata().context("reading", "the source volume")?;
    if !metadata.is_file() {
        return Err(HostError::Invalid("expected a regular volume file".into()));
    }
    if metadata.mode() & 0o7777 != 0o600 {
        return Ok(None);
    }
    files::remove_file(temporary)?;
    match fclonefileat(source, CWD, temporary, CloneFlags::NOOWNERCOPY) {
        Ok(()) => open_volume(temporary, Access::Write).map(Some),
        Err(Errno::XDEV | Errno::NOTSUP | Errno::OPNOTSUPP | Errno::NOSYS) => Ok(None),
        Err(error) => Err(error).context("cloning", temporary.display()),
    }
}

/// The VM can change its disk after publication. Only the temporary file may be verified.
fn materialize(paths: &Paths, base: Sha256, length: u64, target: &File) -> Result<(), HostError> {
    let (source, record) =
        find_image(paths, &base)?.ok_or_else(|| HostError::Missing(format!("no image {base}")))?;
    if record.format != ImageFormat::Raw {
        return Err(HostError::Invalid(
            "materialization needs an admitted raw image".into(),
        ));
    }
    let bytes = record.virtual_size;
    if bytes == 0 || !bytes.is_multiple_of(512) || bytes > length {
        return Err(HostError::Invalid(format!(
            "cannot materialize a {bytes} byte image onto a {length} byte disk"
        )));
    }
    let file = open_volume(&source, Access::Read)?;
    let meta = file.metadata().context("reading", source.display())?;
    if !meta.is_file() || meta.len() != bytes {
        return Err(HostError::Invalid(format!(
            "image {base} has an unexpected size or type"
        )));
    }
    copy_file(&file, target).context("copying", source.display())?;
    if target.metadata().context("checking", "a new disk")?.len() != bytes {
        return Err(HostError::Invalid(
            "the new disk differs in size from its image".into(),
        ));
    }
    target.set_len(length).context("sizing", "a new disk")?;
    target.sync_all().context("syncing", "a new disk")?;
    rustix::fs::seek(target, SeekFrom::Start(0)).context("rewinding", "a new disk")?;
    let mut hash = sha2::Sha256::new();
    let mut copied = target.take(bytes);
    let mut buffer = vec![0; COPY_BUFFER];
    while copied.limit() > 0 {
        let read = copied
            .read(&mut buffer)
            .context("verifying", "a new disk")?;
        if read == 0 {
            return Err(HostError::Invalid("the new disk was truncated".into()));
        }
        hash.update(&buffer[..read]);
    }
    if Sha256::new(hash.finalize().into()) != base {
        return Err(HostError::Invalid(format!(
            "the new disk does not match image {base}"
        )));
    }
    Ok(())
}

/// Shares the blocks where the file system can, and otherwise copies all but the holes.
fn copy_file(file: &File, target: &File) -> io::Result<()> {
    #[cfg(not(target_os = "macos"))]
    if rustix::fs::ioctl_ficlone(target, file).is_ok() {
        return Ok(());
    }
    copy_extents(file, target)
}

fn copy_extents(source: &File, target: &File) -> io::Result<()> {
    copy_with_seek(source, target, |offset| rustix::fs::seek(source, offset))
}

fn copy_with_seek(
    source: &File,
    target: &File,
    mut seek: impl FnMut(SeekFrom) -> rustix::io::Result<u64>,
) -> io::Result<()> {
    use rustix::io::Errno;
    let unsupported = [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS];
    let length = source.metadata()?.len();
    // A failed reflink may have touched the temporary file.
    target.set_len(0)?;
    target.set_len(length)?;
    let mut position = 0;
    while position < length {
        let start = match seek(SeekFrom::Data(position)) {
            Ok(start) => start,
            // Only a hole is left.
            Err(Errno::NXIO) => break,
            Err(error) if unsupported.contains(&error) => {
                copy_without_extents(source, target, position, length)?;
                break;
            }
            Err(error) => return Err(error.into()),
        };
        if start < position || start >= length {
            return Err(io::ErrorKind::InvalidData.into());
        }
        position = match seek(SeekFrom::Hole(start)) {
            Ok(end) if end > start && end <= length => end,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if unsupported.contains(&error) => {
                copy_without_extents(source, target, start, length)?;
                break;
            }
            Err(error) => return Err(error.into()),
        };
        rustix::fs::seek(source, SeekFrom::Start(start))?;
        rustix::fs::seek(target, SeekFrom::Start(start))?;
        let wanted = position - start;
        if io::copy(&mut source.take(wanted), &mut &*target)? != wanted {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    if source.metadata()?.len() != length {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// Some filesystems offer sparse writes without exposing a map of their holes.
fn copy_without_extents(
    source: &File,
    target: &File,
    mut offset: u64,
    length: u64,
) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0; COPY_BUFFER];
    while offset < length {
        let count = (length - offset).min(COPY_BUFFER as u64) as usize;
        let chunk = &mut buffer[..count];
        source.read_exact_at(chunk, offset)?;
        write_sparse_blocks(target, offset, chunk)?;
        offset += count as u64;
    }
    Ok(())
}

/// The target range must be fresh or zeroed because zero blocks are skipped.
fn write_sparse_blocks(target: &File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    const BLOCK: usize = 64 << 10;
    let mut run = 0;
    for (index, block) in bytes.chunks(BLOCK).enumerate() {
        if all_zero(block) {
            let start = index * BLOCK;
            if run < start {
                target.write_all_at(&bytes[run..start], offset + run as u64)?;
            }
            run = start + block.len();
        }
    }
    if run < bytes.len() {
        target.write_all_at(&bytes[run..], offset + run as u64)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use roost_forms::{Sample, forms};
    use roost_types::UnixMillis;
    use serde_json::Value;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_clones_are_private_and_read_only_sources_use_sparse_copies() {
        use std::os::unix::fs::{FileExt, PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("volume");
        let temporary = directory.path().join(".copy.new");
        let file = files::create_new(&source, 0o600).unwrap();
        let offset = 32 << 20;
        file.write_all_at(b"old", offset).unwrap();
        std::fs::write(&temporary, "interrupted").unwrap();
        let fs = rustix::fs::fstatfs(&file).unwrap();
        let cloned = clone_volume(&file, &temporary).unwrap();
        if fs.f_fstypename.map(|c| c as u8).starts_with(b"apfs\0") {
            assert!(cloned.is_some());
        }
        if let Some(clone) = cloned {
            assert_eq!(clone.metadata().unwrap().mode() & 0o777, 0o600);
            clone.write_all_at(b"new", offset).unwrap();
            let mut data = [0; 3];
            file.read_exact_at(&mut data, offset).unwrap();
            assert_eq!(&data, b"old");
        }

        file.set_permissions(std::fs::Permissions::from_mode(0o400))
            .unwrap();
        assert!(clone_volume(&file, &temporary).unwrap().is_none());
        let copy = copy_bytes(&source, &temporary).unwrap();
        let metadata = copy.metadata().unwrap();
        assert_eq!(metadata.len(), offset + 3);
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert!(metadata.blocks() * 512 < 1 << 20);
        let mut data = [0; 3];
        copy.read_exact_at(&mut data, offset).unwrap();
        assert_eq!(&data, b"old");
    }

    #[test]
    fn sparse_copy_does_not_require_extent_queries() {
        use rustix::io::Errno;
        use std::os::unix::fs::FileExt;
        let mut bytes = vec![0; 3 * COPY_BUFFER + 7];
        bytes[..4].copy_from_slice(b"head");
        bytes[COPY_BUFFER - 2..COPY_BUFFER + 2].copy_from_slice(b"data");
        bytes[3 * COPY_BUFFER..].copy_from_slice(b"trailer");
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(&bytes, 0).unwrap();
        for kinds in [
            vec![Err(Errno::INVAL)],
            vec![Ok(0), Err(Errno::NOTSUP)],
            vec![Ok(0), Ok(7), Err(Errno::NOSYS)],
            vec![Ok(0), Ok(7), Ok(55), Err(Errno::OPNOTSUPP)],
        ] {
            let mut answers = kinds.into_iter();
            let target = tempfile::tempfile().unwrap();
            target
                .write_all_at(b"old", (2 * COPY_BUFFER) as u64)
                .unwrap();
            copy_with_seek(&source, &target, |_| answers.next().unwrap()).unwrap();
            let mut actual = vec![0; bytes.len()];
            target.read_exact_at(&mut actual, 0).unwrap();
            assert!(bytes == actual);
            let metadata = target.metadata().unwrap();
            assert_eq!(metadata.len(), bytes.len() as u64);
            assert!(metadata.blocks() * 512 < COPY_BUFFER as u64);
        }
    }

    #[test]
    fn sparse_copy_fails_on_io_errors_and_non_advancing_extents() {
        use rustix::io::Errno;
        let source = tempfile::tempfile().unwrap();
        source.set_len(64).unwrap();
        for kinds in [
            vec![Err(Errno::IO)],
            vec![Ok(0), Err(Errno::IO)],
            vec![Ok(3), Ok(3)],
            vec![Ok(2), Ok(1)],
            vec![Ok(0), Ok(65)],
        ] {
            let mut answers = kinds.into_iter();
            let target = tempfile::tempfile().unwrap();
            assert!(copy_with_seek(&source, &target, |_| answers.next().unwrap()).is_err());
        }
    }

    /// What is in the file next to the object, which was written with `T` in mind.
    fn again<T: Record>(sample: &Sample) -> Result<Value, String> {
        let directory = tempfile::tempdir().unwrap();
        let object = directory.path().join("disk.img");
        let text = toml::to_string(&sample.value).map_err(|error| error.to_string())?;
        std::fs::write(record_path(&object), text).unwrap();
        let read = read_record::<T>(&object).map_err(|error| error.to_string())?;
        write_record(&object, &read.unwrap()).unwrap();
        let text = std::fs::read_to_string(record_path(&object)).unwrap();
        toml::from_str(&text).map_err(|error| error.to_string())
    }

    #[test]
    fn what_lies_next_to_a_disk_can_be_read_by_every_version() {
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let of_a_vm = |purpose, format| new_record(Some(vm), purpose, format);
        let volumes = [
            of_a_vm(
                Purpose::Disk,
                VolumeFormat::Overlay {
                    base: Sha256::new([3; 32]),
                    size: GiB(5),
                },
            ),
            of_a_vm(Purpose::Nvram, VolumeFormat::Raw),
            of_a_vm(Purpose::Seed, VolumeFormat::Raw),
            new_record(None, Purpose::Disk, VolumeFormat::Raw),
        ];
        let images = [ImageFormat::Raw, ImageFormat::Qcow2].map(|format| ImageRecord {
            v: RECORD_VERSION,
            format,
            virtual_size: 1 << 30,
        });
        let sample =
            |title: &str, text: String| Sample::new(title, toml::from_str::<Value>(&text).unwrap());
        let volumes = volumes.map(|record| sample("volume", toml::to_string(&record).unwrap()));
        let images = images.map(|record| sample("image", toml::to_string(&record).unwrap()));
        forms!("records").check(
            &[&volumes[..], &images[..]].concat(),
            |sample| match sample.kind() {
                "volume" => again::<VolumeRecord>(sample),
                _ => again::<ImageRecord>(sample),
            },
        );
    }
}
