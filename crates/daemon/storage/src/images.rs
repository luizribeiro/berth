//! Images. A name says which content it means, and content is stored once, by its digest.
//!
//! A digest alone gives nobody access to content that is here already: whoever adds a name for it
//! must be allowed to use it under another name, or bring the content along.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use berth_api::{
    Applied, Image, ImageSpec, ImageState, ImageStatus, Kind, Problem, ProblemCode, PutRequest, Vm,
};
use berth_auth::{Permit, Principal, Privilege, Target};
use berth_fleet_core::ImageFacts;
use berth_privd_proto::{AdmitImage, PoolId, StorageRequest};
use berth_service::{About, BoxRead, ImageContent, ImageSource, ImportImage, WriteOptions};
use berth_spec::{DiskSource, ImageRef, code};
use berth_store::{Expect, Record, StoreError, Tx, Versioned};
use berth_types::{Arch, ImageFormat, Labels, Name, NodeId, Sha256, UnixMillis, VmId};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, time::timeout};

use crate::{
    conflict, fetch,
    inspect::format_key,
    internal, invalid,
    objects::{self, Meta, Object, WithMeta},
    service::Storage,
    staging::{STALLED, Staged, Transfer},
    world::holds,
};

const READ_BUFFER: usize = 256 << 10;
/// Not every use has to be written down. This is much less than the shortest time that a node can keep
/// an image for, because a VM that is being made has it for some minutes before it holds it.
const NOTE_USE_EVERY: u64 = 10 * 60_000;

/// What a name means.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageRow {
    pub name: Name,
    pub meta: Meta,
    pub spec: ImageSpec,
    /// Whether this name may be used for the content, if the content is here.
    pub proven: bool,
    /// Since when the name has this digest. VMs that are older use what it meant before.
    since: UnixMillis,
    /// Whether the download may go to private addresses, decided when the URL was set.
    pub anywhere: bool,
    pub failure: Option<String>,
}

impl Record for ImageRow {
    const KIND: &'static str = "image";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.name.to_string()
    }
}

impl Object for ImageRow {
    const API_KIND: Kind = Kind::Image;

    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn name(&self) -> &Name {
        &self.name
    }
}

impl WithMeta for ImageRow {
    fn with_meta(self, meta: Meta) -> Self {
        Self { meta, ..self }
    }
}

impl ImageRow {
    fn used_by(&self, vms: &[Vm]) -> Vec<VmId> {
        let uses = |vm: &&Vm| {
            vm.spec.disks.values().any(|disk| match &disk.source {
                DiskSource::Image(ImageRef::Name(name)) => {
                    *name == self.name && vm.metadata.created_at >= self.since
                }
                DiskSource::Image(ImageRef::Digest(digest)) => *digest == self.spec.sha256,
                DiskSource::Blank | DiskSource::Volume(_) => false,
            })
        };
        let vms = vms.iter().filter(uses);
        vms.filter_map(|vm| vm.metadata.id.parse().ok()).collect()
    }
}

/// A write of an image that was found to be allowed.
struct Change {
    name: Name,
    /// `None` keeps them.
    labels: Option<Labels>,
    spec: ImageSpec,
    proven: bool,
    anywhere: bool,
}

impl Change {
    fn apply(
        self,
        current: Option<&ImageRow>,
        options: &WriteOptions,
        now: UnixMillis,
    ) -> ImageRow {
        let same = current.filter(|current| current.spec == self.spec);
        let same_content = current.filter(|current| current.spec.sha256 == self.spec.sha256);
        let meta = current.map(|current| &current.meta);
        let labels = self.labels.or_else(|| Some(meta?.labels.clone()));
        let failure = same.and_then(|same| same.failure.clone());
        ImageRow {
            meta: Meta::next(
                meta,
                labels.unwrap_or_default(),
                same.is_some(),
                options,
                now,
            ),
            name: self.name,
            proven: self.proven,
            since: same_content.map_or(now, |current| current.since),
            anywhere: self.anywhere || same.is_some_and(|same| same.anywhere),
            failure: failure.filter(|_| !self.proven),
            spec: self.spec,
        }
    }
}

/// What the caller of a write may do with the image that it describes.
#[derive(Default)]
struct Claim {
    /// The caller may use the content, if it is here.
    proven: bool,
    is_here: bool,
    /// Downloads for the caller may go to private addresses.
    anywhere: bool,
}

/// A verified image on this node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentRow {
    pub digest: Sha256,
    pub format: ImageFormat,
    /// Known only for content that came from another node.
    arch: Option<Arch>,
    size: u64,
    pub virtual_size: u64,
    pub pool: Name,
    imported_at: UnixMillis,
    last_used: UnixMillis,
}

impl Record for ContentRow {
    const KIND: &'static str = "image-content";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.digest.to_string()
    }
}

impl ContentRow {
    pub fn facts(&self, declared: Option<Arch>) -> ImageFacts {
        ImageFacts {
            digest: self.digest,
            format: self.format,
            arch: declared.or(self.arch),
            size: self.size,
            virtual_size: self.virtual_size,
        }
    }
}

/// How verified content is described when it is added.
pub struct Declared {
    pub digest: Sha256,
    pub format: ImageFormat,
    pub arch: Option<Arch>,
    pub pool: PoolId,
    pub expected_virtual_size: Option<u64>,
}

fn changed(name: &Name) -> Problem {
    let detail = format!("the image {name} is not the content that the request was made for");
    Problem::new(ProblemCode::PinMismatch, detail)
}

fn other_format(format: ImageFormat) -> Problem {
    let message = format!("this content is {}", format_key(format));
    invalid("format", code::INVALID, message)
}

pub fn not_uploaded(name: &Name) -> Problem {
    conflict(format!("the image {name} was not uploaded yet"))
}

async fn receive(mut bytes: BoxRead, staged: &mut Staged) -> Result<(), Problem> {
    let mut buffer = vec![0; READ_BUFFER];
    loop {
        let read = timeout(STALLED, bytes.read(&mut buffer)).await;
        let read = read
            .map_err(|_| Problem::new(ProblemCode::Timeout, "the image stopped arriving"))?
            .map_err(|_| Problem::new(ProblemCode::Invalid, "the image ended early"))?;
        if read == 0 {
            return Ok(());
        }
        staged.write(&buffer[..read]).await?;
    }
}

impl Storage {
    pub async fn image_rows(&self) -> Result<Vec<Versioned<ImageRow>>, Problem> {
        Ok(self.deps.store.read(|tx| tx.list::<ImageRow>()).await?)
    }

    pub async fn image_row(&self, name: &Name) -> Result<Option<Versioned<ImageRow>>, Problem> {
        objects::find(&self.deps.store, name.to_string()).await
    }

    pub async fn content(&self, digest: &Sha256) -> Result<Option<ContentRow>, Problem> {
        let key = digest.to_string();
        let row = self.deps.store.read(move |tx| tx.get(&key)).await?;
        Ok(row.map(|row| row.record))
    }

    fn image_view(
        &self,
        stored: &Versioned<ImageRow>,
        content: Option<&ContentRow>,
        vms: &[Vm],
        track_pull: bool,
    ) -> Image {
        let row = &stored.record;
        let content = content.filter(|_| row.proven);
        let pull = track_pull
            .then(|| self.pulls.state(&row.name, stored.version))
            .flatten();
        let state = match (content, pull, &row.failure) {
            (Some(_), _, _) => ImageState::Ready,
            (None, Some(state), _) => state,
            (None, None, Some(reason)) => ImageState::Failed {
                reason: reason.clone(),
            },
            (None, None, None) => ImageState::Pending,
        };
        let status = ImageStatus {
            state,
            node: self.deps.node.id,
            size: content.map_or(0, |content| content.size),
            virtual_size: content.map_or(0, |content| content.virtual_size),
            imported_at: content.map(|content| content.imported_at),
            used_by: row.used_by(vms),
        };
        objects::resource(stored, row.spec.clone(), status)
    }

    /// A digest stands for the name that it has here.
    pub async fn image_target(&self, image: &ImageRef) -> Result<Target, Problem> {
        let row = match image {
            ImageRef::Name(name) => self.image_row(name).await?.map(|row| row.record),
            ImageRef::Digest(digest) => Some(
                self.named(digest)
                    .await?
                    .ok_or_else(|| objects::missing(Kind::Image))?,
            ),
        };
        let name = match (image, &row) {
            (_, Some(row)) => row.name.clone(),
            (ImageRef::Name(name), None) => name.clone(),
            (ImageRef::Digest(_), None) => return Err(objects::missing(Kind::Image)),
        };
        let mut target = Target::image(name, self.deps.node.id);
        target.managed_by = row.and_then(|row| row.meta.managed_by);
        Ok(target)
    }

    /// One of the names that content may be used by.
    async fn named(&self, digest: &Sha256) -> Result<Option<ImageRow>, Problem> {
        let mut rows = self.image_rows().await?.into_iter().map(|row| row.record);
        Ok(rows.find(|row| row.proven && row.spec.sha256 == *digest))
    }

    pub async fn images(&self) -> Result<Vec<Image>, Problem> {
        let vms = self.vms().await?;
        let (rows, contents) = self
            .deps
            .store
            .read(|tx| Ok((tx.list::<ImageRow>()?, tx.list::<ContentRow>()?)))
            .await?;
        let contents = contents
            .into_iter()
            .map(|row| (row.record.digest, row.record));
        let contents: BTreeMap<_, _> = contents.collect();
        let views = rows.iter().map(|row| {
            let content = contents.get(&row.record.spec.sha256);
            self.image_view(row, content, &vms, true)
        });
        Ok(views.collect())
    }

    async fn show(&self, row: &Versioned<ImageRow>, track_pull: bool) -> Result<Image, Problem> {
        let content = self.content(&row.record.spec.sha256).await?;
        Ok(self.image_view(row, content.as_ref(), &self.vms().await?, track_pull))
    }

    pub async fn image(&self, permit: &Permit) -> Result<Image, Problem> {
        let row = objects::get(&self.deps.store, permit.image_name()?.to_string()).await?;
        self.show(&row, true).await
    }

    /// Whether the caller may use this content under some name already.
    async fn may_use(&self, who: Option<&Principal>, digest: &Sha256) -> Result<bool, Problem> {
        for row in self.image_rows().await?.into_iter().map(|row| row.record) {
            let target = Target::image(row.name.clone(), self.deps.node.id);
            if row.proven
                && row.spec.sha256 == *digest
                && holds(&*self.world, who, Privilege::ImageUse, &target)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Checks what an image is declared to be. The caller has the turn for its digest.
    async fn claim(
        &self,
        who: Option<&Principal>,
        spec: &ImageSpec,
        current: Option<&ImageRow>,
    ) -> Result<Claim, Problem> {
        if let Some(url) = &spec.url {
            fetch::check(url)
                .map_err(|problem| invalid("url", code::UNSUPPORTED, problem.detail))?;
        }
        self.known_pool(&spec.storage).await?;
        let content = self.content(&spec.sha256).await?;
        let mut proven =
            current.is_some_and(|current| current.proven && current.spec.sha256 == spec.sha256);
        if let Some(content) = &content {
            proven = proven || self.may_use(who, &spec.sha256).await?;
            if proven && content.format != spec.format {
                return Err(other_format(content.format));
            }
        }
        let pool = self.world.pool_target(spec.storage.clone())?;
        let anywhere =
            spec.url.is_some() && holds(&*self.world, who, Privilege::StorageModify, &pool)?;
        Ok(Claim {
            proven,
            is_here: content.is_some(),
            anywhere,
        })
    }

    pub async fn put_image(
        self: &Arc<Self>,
        permit: &Permit,
        put: PutRequest<ImageSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        let name = permit.image_name()?.clone();
        if !options.release {
            self.inspector.check_available()?;
        }
        // Until the name is on record, nobody would know that it needs the content.
        let _turn = self.contents.take(put.spec.sha256).await;
        let current = self.image_row(&name).await?;
        objects::check(current.as_ref(), &options)?;
        let current = current.as_ref().map(|current| &current.record);
        let (dry_run, release) = (options.dry_run, options.release);
        let claim = match release {
            true => Claim::default(),
            false => self.claim(permit.principal(), &put.spec, current).await?,
        };
        let ready = claim.proven && claim.is_here;
        let downloads = put.spec.url.is_some() && !ready;
        if !release && !dry_run && !ready && !downloads {
            let problem = conflict("the content of the image is not here");
            return Err(problem.with_hint("upload it, or give a URL"));
        }

        let change = Change {
            name: name.clone(),
            labels: Some(put.labels),
            spec: put.spec,
            proven: claim.proven,
            anywhere: claim.anywhere,
        };
        let applied = self.write_image(change, options).await?;
        if !release && !dry_run && downloads {
            self.pull(&name);
        }
        Ok(Applied {
            changed: applied.changed,
            object: self
                .show(&applied.object, !dry_run || !applied.changed)
                .await?,
        })
    }

    async fn write_image(
        &self,
        change: Change,
        options: WriteOptions,
    ) -> Result<Applied<Versioned<ImageRow>>, Problem> {
        let (name, now, write) = (change.name.clone(), self.now(), options.clone());
        let next =
            move |_: &Tx<'_>, current: Option<&ImageRow>| Ok(change.apply(current, &write, now));
        let key = name.to_string();
        let dry_run = options.dry_run;
        let applied = objects::put(&self.deps.store, key, options, now, next).await?;
        if !dry_run {
            self.pulls.look_again(&name);
        }
        Ok(applied)
    }

    pub async fn stage(&self, pool: &PoolId, transfer: Arc<Transfer>) -> Result<Staged, Problem> {
        let most = self.world.settings()?.max_size();
        Staged::create(self.deps.host.paths().staging(pool), transfer, most).await
    }

    pub async fn raw_image(&self, digest: Sha256, storage: &Name) -> Result<Sha256, Problem> {
        let content = self
            .content(&digest)
            .await?
            .ok_or_else(|| objects::missing(Kind::Image))?;
        if content.format == ImageFormat::Raw {
            return Ok(digest);
        }
        self.convert(content, storage).await
    }

    async fn convert(&self, content: ContentRow, storage: &Name) -> Result<Sha256, Problem> {
        self.inspector.check_available()?;
        let _slot = self.copying.acquire().await;
        let pool = self.known_pool(storage).await?;
        let digest = content.digest;
        let file = {
            let _turn = self.contents.take(digest).await;
            let current = self
                .content(&digest)
                .await?
                .ok_or_else(|| objects::missing(Kind::Image))?;
            if (current.format, current.size, current.virtual_size)
                != (content.format, content.size, content.virtual_size)
            {
                return Err(StoreError::Stale.into());
            }
            let path = self.deps.host.paths().image(&PoolId(current.pool), &digest);
            let file = tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                .open(path)
                .await
                .map_err(|error| internal(format!("opening an image: {error}")))?;
            let metadata = file
                .metadata()
                .await
                .map_err(|error| internal(format!("reading image metadata: {error}")))?;
            if !metadata.is_file() || metadata.len() != current.size {
                return Err(internal(
                    "the image file does not match its recorded size and type",
                ));
            }
            // Removal may unlink this inode once we hold the descriptor.
            file
        };
        let mut staged = self.stage(&pool, Arc::default()).await?;
        let size = content.virtual_size;
        let (converted, format) = match content.format {
            ImageFormat::Qcow2 => {
                staged.expect(size)?;
                let raw = self
                    .inspector
                    .expand(file.into_std().await, digest, size, &mut staged)
                    .await?;
                (raw, ImageFormat::Raw)
            }
            ImageFormat::Raw => {
                let pack = crate::qcow2::pack(file, size, digest, &mut staged);
                let packed = timeout(std::time::Duration::from_secs(1800), pack)
                    .await
                    .map_err(|_| {
                        Problem::new(ProblemCode::Timeout, "packing the image took too long")
                    })??;
                (packed, ImageFormat::Qcow2)
            }
        };
        let declared = Declared {
            digest: converted,
            format,
            arch: content.arch,
            pool,
            expected_virtual_size: Some(size),
        };
        // Concurrent creations can finish converting the same image together.
        let _turn = self.contents.take(converted).await;
        let admitted = self.admit(staged, declared).await?;
        self.note_use(&admitted).await?;
        Ok(converted)
    }

    pub async fn convert_image(
        &self,
        name: &Name,
        request: berth_api::ConvertImage,
        options: WriteOptions,
    ) -> Result<Image, Problem> {
        let berth_api::ConvertImage {
            source,
            sha256,
            format,
            storage,
        } = request;
        if self.image_row(name).await?.is_some() {
            return Err(conflict(format!("the image {name} already exists")));
        }
        let (row, content) = self.meaning(&source, sha256).await?;
        let content = content.ok_or_else(|| not_uploaded(&source))?;
        if format == content.format {
            return Err(invalid(
                "format",
                code::INVALID,
                "choose a different format from the source",
            ));
        }
        let arch = row.spec.arch.or(content.arch);
        let digest = self.convert(content, &storage).await?;
        let _turn = self.contents.take(digest).await;
        let change = Change {
            name: name.clone(),
            labels: None,
            spec: ImageSpec {
                url: None,
                sha256: digest,
                format,
                arch,
                storage,
            },
            proven: true,
            anywhere: false,
        };
        let (write, now) = (options.clone(), self.now());
        // The source can be repointed and the destination claimed while the bytes are copied.
        let next = move |tx: &Tx<'_>, current: Option<&ImageRow>| {
            if current.is_some() {
                return Err(conflict("the destination image already exists").into());
            }
            let still = tx.get::<ImageRow>(source.as_str())?;
            if !still.is_some_and(|stored| stored.record == row) {
                return Err(changed(&source).into());
            }
            if tx.get::<ContentRow>(&digest.to_string())?.is_none() {
                return Err(StoreError::Stale);
            }
            Ok(change.apply(None, &write, now))
        };
        let applied = objects::put(&self.deps.store, name.to_string(), options, now, next).await?;
        self.show(&applied.object, true).await
    }

    /// Verifies staged content and adds it, unless it is here already. The caller has the turn for
    /// its digest.
    pub async fn admit(&self, staged: Staged, declared: Declared) -> Result<ContentRow, Problem> {
        let Declared {
            digest,
            format,
            arch,
            pool,
            expected_virtual_size,
        } = declared;
        let check_size = |actual| {
            if expected_virtual_size.is_some_and(|expected| expected != actual) {
                return Err(internal("the converted image has the wrong size"));
            }
            Ok(())
        };
        let staged = staged.finish(&digest).await?;
        if let Some(existing) = self.content(&digest).await? {
            return if existing.format == format {
                check_size(existing.virtual_size)?;
                Ok(existing)
            } else {
                Err(other_format(existing.format))
            };
        }
        let virtual_size = self.inspector.inspect(staged.open()?, format).await?;
        check_size(virtual_size)?;
        let request = StorageRequest::AdmitImage(AdmitImage {
            pool: pool.clone(),
            staged: staged.name().clone(),
            sha256: digest,
            format,
            virtual_size,
        });
        self.ask(request).await?;
        let now = self.now();
        let content = ContentRow {
            digest,
            format,
            arch,
            size: staged.size,
            virtual_size,
            pool: pool.0,
            imported_at: now,
            last_used: now,
        };
        let row = content.clone();
        let stored = self.deps.store.write(move |tx| {
            // The host has it already, and nobody would remove what has no record.
            tx.use_reserve();
            tx.put(&row, Expect::Any)
        });
        stored.await?;
        Ok(content)
    }

    pub async fn import_image(
        &self,
        permit: &Permit,
        import: ImportImage,
        bytes: BoxRead,
        options: WriteOptions,
    ) -> Result<Image, Problem> {
        let name = permit.image_name()?.clone();
        self.inspector.check_available()?;
        // Before the content arrives, because that may take long.
        objects::check(self.image_row(&name).await?.as_ref(), &options)?;
        let pool = self.known_pool(&import.storage).await?;
        let _slot = self.uploading.try_acquire().map_err(|_| {
            Problem::new(ProblemCode::Unavailable, "too many images arrive already")
        })?;
        let mut staged = self.stage(&pool, Arc::default()).await?;
        receive(bytes, &mut staged).await?;

        // Until the name is on record, nobody would know that it needs the content.
        let _turn = self.contents.take(import.sha256).await;
        let declared = Declared {
            digest: import.sha256,
            format: import.format,
            arch: None,
            pool,
            expected_virtual_size: None,
        };
        self.admit(staged, declared).await?;
        let change = Change {
            name,
            labels: None,
            spec: ImageSpec {
                url: None,
                sha256: import.sha256,
                format: import.format,
                arch: import.arch,
                storage: import.storage,
            },
            proven: true,
            anywhere: false,
        };
        self.show(&self.write_image(change, options).await?.object, true)
            .await
    }

    pub async fn delete_image(
        &self,
        permit: &Permit,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        let name = permit.image_name()?;
        let get = || objects::get::<ImageRow>(&self.deps.store, name.to_string());
        let digest = get().await?.record.spec.sha256;
        // Whoever creates a VM has this turn after the VM is on record, so none is missed below.
        let _turn = self.contents.take(digest).await;
        let row = get().await?;
        if row.record.spec.sha256 != digest {
            return Err(StoreError::Stale.into());
        }
        objects::check(Some(&row), &options)?;
        let mut vms = self.all_vms().await?;
        let users = row.record.used_by(&vms);
        if !users.is_empty() {
            vms.retain(|vm| vm.metadata.id.parse().is_ok_and(|id| users.contains(&id)));
            let named = objects::some_of(vms.into_iter().map(|vm| vm.metadata.name));
            return Err(conflict(format!("the image is used by the VMs {named}")));
        }
        let is_last = self.names_of(&digest).await? == [name.clone()].into();
        if is_last {
            let kept = self.volumes_on(&digest).await?;
            if !kept.is_empty() {
                let named = objects::some_of(kept.into_iter());
                let detail =
                    format!("the image is under the volumes {named}, which VMs left behind");
                return Err(conflict(detail));
            }
        }
        if options.dry_run {
            return Ok(());
        }
        if is_last {
            self.remove_content(&digest).await?;
        }
        objects::delete(&self.deps.store, row, self.now()).await?;
        self.pulls.look_again(name);
        Ok(())
    }

    /// The names that need the content to stay.
    async fn names_of(&self, digest: &Sha256) -> Result<BTreeSet<Name>, Problem> {
        let rows = self.image_rows().await?.into_iter().map(|row| row.record);
        let rows = rows.filter(|row| row.proven && row.spec.sha256 == *digest);
        Ok(rows.map(|row| row.name).collect())
    }

    /// The host refuses while a volume needs the content. The caller has the turn.
    async fn remove_content(&self, digest: &Sha256) -> Result<(), Problem> {
        let Some(content) = self.content(digest).await? else {
            return Ok(());
        };
        let request = StorageRequest::RemoveImage {
            pool: PoolId(content.pool),
            digest: *digest,
        };
        self.ask_to_remove(request).await?;
        let key = digest.to_string();
        let forgotten = self.deps.store.write(move |tx| {
            tx.use_reserve();
            tx.delete::<ContentRow>(&key, Expect::Any)
        });
        Ok(forgotten.await?)
    }

    async fn note_use(&self, content: &ContentRow) -> Result<(), Problem> {
        let now = self.now();
        if now.0.saturating_sub(content.last_used.0) < NOTE_USE_EVERY {
            return Ok(());
        }
        let key = content.digest.to_string();
        let noted = self.deps.store.write(move |tx| {
            if let Some(mut stored) = tx.get::<ContentRow>(&key)? {
                stored.record.last_used = now;
                tx.put(&stored.record, Expect::Version(stored.version))?;
            }
            Ok(())
        });
        Ok(noted.await?)
    }

    /// Removes content that has no name and that no volume needs.
    pub async fn sweep(&self) -> Result<(), Problem> {
        let contents = self.deps.store.read(|tx| tx.list::<ContentRow>()).await?;
        for digest in contents.into_iter().map(|row| row.record.digest) {
            if let Err(problem) = self.sweep_content(&digest).await {
                tracing::warn!(%digest, %problem, "cannot remove an unused image");
            }
        }
        Ok(())
    }

    async fn sweep_content(&self, digest: &Sha256) -> Result<(), Problem> {
        let _turn = self.contents.take(*digest).await;
        // It may have been removed while this waited.
        let Some(content) = self.content(digest).await? else {
            return Ok(());
        };
        let idle = self.now().0.saturating_sub(content.last_used.0);
        if idle < self.world.settings()?.keep_unused().0 || !self.names_of(digest).await?.is_empty()
        {
            return Ok(());
        }
        match self.remove_content(digest).await {
            Err(problem) if problem.code == ProblemCode::Conflict => self.note_use(&content).await,
            removed => removed,
        }
    }

    pub async fn pin_images(
        &self,
        names: &BTreeSet<Name>,
    ) -> Result<BTreeMap<Name, Sha256>, Problem> {
        let mut pins = BTreeMap::new();
        for name in names {
            let row = self.image_row(name).await?.ok_or_else(|| {
                Problem::new(ProblemCode::NotFound, format!("there is no image {name}"))
            })?;
            pins.insert(name.clone(), row.record.spec.sha256);
        }
        Ok(pins)
    }

    pub async fn ensure_image(
        self: &Arc<Self>,
        image: &ImageRef,
        pin: Sha256,
        storage: &Name,
        sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        self.inspector.check_available()?;
        let name = match image {
            ImageRef::Name(name) => {
                let row = self.image_row(name).await?;
                if row.is_some_and(|row| row.record.spec.sha256 == pin) {
                    return self.ensure_named(name, pin).await;
                }
                Some(name)
            }
            ImageRef::Digest(digest) => {
                if *digest != pin {
                    let detail = "the image and its pin are different digests";
                    return Err(Problem::new(ProblemCode::PinMismatch, detail));
                }
                if let Some(facts) = self.ensure_present(&pin).await? {
                    return Ok(facts);
                }
                None
            }
        };
        let mut failure = None;
        for source in sources {
            let ImageSource::Node(node) = source else {
                continue;
            };
            let (from, name) = (*node, name.cloned());
            let (this, pool) = (Arc::clone(self), storage.clone());
            // Others may wait for the same copy, so it goes on without the caller.
            let copied = tokio::spawn(async move { this.copy(from, pin, name, pool).await });
            match copied.await.map_err(|error| internal(error.to_string()))? {
                Ok(facts) => return Ok(facts),
                Err(problem) => failure = Some(problem),
            }
        }
        if let Some(problem) = failure {
            return Err(problem);
        }
        match name {
            Some(name) => Err(changed(name)),
            None if sources.is_empty() => Err(objects::missing(Kind::Image)),
            // A URL does not say which format the image has.
            None => Err(Problem::not_implemented(
                "fetching an image by its digest alone",
            )),
        }
    }

    /// What a name means, if that still is this content, and the content if the name can be used.
    pub async fn meaning(
        &self,
        name: &Name,
        digest: Sha256,
    ) -> Result<(ImageRow, Option<ContentRow>), Problem> {
        let _turn = self.contents.take(digest).await;
        let row = self.image_row(name).await?.map(|row| row.record);
        let row = row
            .filter(|row| row.spec.sha256 == digest)
            .ok_or_else(|| changed(name))?;
        let content = self.content(&digest).await?.filter(|_| row.proven);
        if let Some(content) = &content {
            self.note_use(content).await?;
        }
        Ok((row, content))
    }

    async fn ensure_present(&self, digest: &Sha256) -> Result<Option<ImageFacts>, Problem> {
        let _turn = self.contents.take(*digest).await;
        let Some(content) = self.content(digest).await? else {
            return Ok(None);
        };
        self.note_use(&content).await?;
        let arch = self.named(digest).await?.and_then(|row| row.spec.arch);
        Ok(Some(content.facts(arch)))
    }

    /// The other node sends the content only if it knows it by this name, which also is what allows
    /// this node to use content that it has already.
    async fn copy(
        &self,
        from: NodeId,
        digest: Sha256,
        name: Option<Name>,
        pool: Name,
    ) -> Result<ImageFacts, Problem> {
        let pool = self.known_pool(&pool).await?;
        let _copy = self.copies.take((from, digest)).await;
        let _slot = self.copying.acquire().await;
        let remote = self.world.peer_image(from, &digest, name.as_ref()).await?;
        let ImageContent { facts, bytes } = remote;
        if let Some(known) = self.ensure_present(&digest).await? {
            let arch = facts.arch.or(known.arch);
            return Ok(ImageFacts { arch, ..known });
        }
        let mut staged = self.stage(&pool, Arc::default()).await?;
        staged.expect(facts.size)?;
        receive(bytes, &mut staged).await?;
        let declared = Declared {
            digest,
            format: facts.format,
            arch: facts.arch,
            pool,
            expected_virtual_size: None,
        };
        let _turn = self.contents.take(digest).await;
        Ok(self.admit(staged, declared).await?.facts(None))
    }

    pub async fn open_content(
        &self,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        let row = match name {
            Some(name) => {
                let row = self.image_row(name).await?.map(|row| row.record);
                let row = row.filter(|row| row.proven && row.spec.sha256 == *digest);
                row.ok_or_else(|| changed(name))?
            }
            None => self
                .named(digest)
                .await?
                .ok_or_else(|| objects::missing(Kind::Image))?,
        };
        let content = self.content(digest).await?;
        let content = content.ok_or_else(|| objects::missing(Kind::Image))?;
        let path = PoolId(content.pool.clone());
        let path = self.deps.host.paths().image(&path, digest);
        let file = tokio::fs::File::open(path).await;
        let file = file.map_err(|error| internal(format!("opening an image: {error}")))?;
        Ok(ImageContent {
            facts: content.facts(row.spec.arch),
            bytes: Box::pin(file),
        })
    }
}
