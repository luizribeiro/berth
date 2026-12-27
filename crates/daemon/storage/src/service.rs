use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError, Weak},
    time::Duration,
};

use async_trait::async_trait;
use berth_api::{
    Applied, Image, ImageSpec, Problem, ProblemCode, PutRequest, StoragePool, StoragePoolSpec, Vm,
    Volume, VolumeSpec,
};
use berth_auth::{Permit, Principal, Privilege, Target};
use berth_fleet_core::ImageFacts;
use berth_ops::host_problem;
use berth_privd_proto::{HostReply, HostRequest, PoolId, RefusalKind};
use berth_service::{
    About, BoxRead, Deps, ImageContent, ImageSource, ImportImage, KeptVolume, StorageService,
    VolumeBase, WriteOptions, projects::ProjectsAfterJoin,
};
use berth_spec::{CloudInitSpec, GuestIdentity, ImageRef};
use berth_store::{Expect, Record as _, StoreError, Tx, Versioned};
use berth_types::{GiB, GuestMetadata, Name, NodeId, Sha256, UnixMillis, VolumeId, VolumeRef};
use reqwest::Certificate;
use tokio::sync::Semaphore;

use crate::{
    fetch::Fetcher,
    inspect::{ChildInspector, Inspector},
    internal,
    pull::Pulls,
    seed, staging,
    turns::Turns,
    volumes::VolumeRow,
    world::{Services, World},
};

const DOWNLOADS: usize = 4;
/// Copies from other nodes do not wait for servers that a user chose.
const COPIES: usize = 4;
const UPLOADS: usize = 8;
const SWEEP_EVERY: Duration = Duration::from_secs(3600);

pub struct Storage {
    pub deps: Deps,
    pub world: Box<dyn World>,
    pub inspector: Box<dyn Inspector>,
    /// Made by the first download that finds root certificates. Uploads work without any.
    fetcher: OnceLock<Fetcher>,
    roots: Vec<Certificate>,
    /// For whoever adds or removes content, or a name that means it. Nobody has one while bytes
    /// arrive, because others who use the same content would wait for them.
    pub contents: Turns<Sha256>,
    /// By the project and the name of the volume.
    pub volumes: Turns<String>,
    pub copies: Turns<(NodeId, Sha256)>,
    pub pulls: Pulls,
    pub downloading: Semaphore,
    pub copying: Semaphore,
    pub uploading: Semaphore,
}

/// Lets a download outlive the request that began it.
pub struct Handle(pub Arc<Storage>);

pub fn new(deps: Deps) -> Arc<dyn StorageService> {
    let inspector = std::env::current_exe().map(|program| ChildInspector { program });
    let inspector: Box<dyn Inspector> = match inspector {
        Ok(inspector) => Box::new(inspector),
        Err(error) => Box::new(NoInspector(error.to_string())),
    };
    let world = Box::new(Services(deps.clone()));
    let storage = Storage::new(deps, world, inspector, &[]);
    storage.clean();
    tokio::spawn(run(Arc::downgrade(&storage)));
    Arc::new(Handle(storage))
}

struct NoInspector(String);

#[async_trait]
impl Inspector for NoInspector {
    fn check_available(&self) -> Result<(), Problem> {
        Err(internal(format!("the path of berthd: {}", self.0)))
    }

    async fn inspect(
        &self,
        _image: std::fs::File,
        _format: berth_types::ImageFormat,
    ) -> Result<u64, Problem> {
        Err(internal(format!("the path of berthd: {}", self.0)))
    }
}

/// Finishes what the last berthd began, and then looks for content that nobody needs.
async fn run(storage: Weak<Storage>) {
    // The first tick is immediate.
    let mut ticks = tokio::time::interval(SWEEP_EVERY);
    let mut resumed = false;
    loop {
        ticks.tick().await;
        let Some(storage) = storage.upgrade() else {
            return;
        };
        if !resumed {
            resumed = true;
            if let Err(problem) = storage.resume().await {
                tracing::error!(%problem, "cannot go on with images and volumes");
            }
        }
        if let Err(problem) = storage.sweep().await {
            tracing::warn!(%problem, "cannot remove unused images");
        }
    }
}

impl Storage {
    pub fn new(
        deps: Deps,
        world: Box<dyn World>,
        inspector: Box<dyn Inspector>,
        roots: &[Certificate],
    ) -> Arc<Self> {
        Arc::new(Self {
            deps,
            world,
            inspector,
            fetcher: OnceLock::new(),
            roots: roots.to_vec(),
            contents: Turns::default(),
            volumes: Turns::default(),
            copies: Turns::default(),
            pulls: Pulls::default(),
            downloading: Semaphore::new(DOWNLOADS),
            copying: Semaphore::new(COPIES),
            uploading: Semaphore::new(UPLOADS),
        })
    }

    pub fn fetcher(&self) -> Result<&Fetcher, Problem> {
        if let Some(fetcher) = self.fetcher.get() {
            return Ok(fetcher);
        }
        let fetcher = Fetcher::new(&self.roots)?;
        Ok(self.fetcher.get_or_init(|| fetcher))
    }

    pub fn now(&self) -> UnixMillis {
        self.deps.clock.now()
    }

    /// Runs before anything can be staged.
    fn clean(&self) {
        let default = self
            .deps
            .host
            .paths()
            .pool(&PoolId(Name::default_storage()));
        let pools = default.parent().and_then(|pools| pools.read_dir().ok());
        let names = pools.into_iter().flatten().flatten();
        let names = names.filter_map(|entry| entry.file_name().to_str()?.parse().ok());
        for pool in names.map(PoolId) {
            if let Err(error) = staging::clean(&self.deps.host.paths().staging(&pool)) {
                tracing::warn!(pool = %pool.0, %error, "cannot clean the staging directory");
            }
        }
    }

    pub async fn ask(&self, request: impl Into<HostRequest>) -> Result<HostReply, Problem> {
        let answer = self.deps.host.call(request.into()).await;
        answer.map_err(host_problem)
    }

    /// Asks for a removal, which an earlier attempt may have finished already.
    pub async fn ask_to_remove(&self, request: impl Into<HostRequest>) -> Result<(), Problem> {
        match self.deps.host.call(request.into()).await {
            Err(refusal) if refusal.kind != RefusalKind::Missing => Err(host_problem(refusal)),
            _ => Ok(()),
        }
    }

    pub async fn resume(self: &Arc<Self>) -> Result<(), Problem> {
        self.resume_volumes().await?;
        self.resume_images().await
    }

    pub async fn vms(&self) -> Result<Vec<Vm>, Problem> {
        self.world.vms().await
    }

    pub async fn all_vms(&self) -> Result<Vec<Vm>, Problem> {
        self.world.all_vms().await
    }
}

/// A lock whose holders never panic halfway through a change.
pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl StorageService for Handle {
    fn join_fleet(
        &self,
        tx: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError> {
        for Versioned { mut record, .. } in tx.list::<VolumeRow>()? {
            tx.delete::<VolumeRow>(&record.key(), Expect::Any)?;
            record.project = projects.of("volume", &record.name, &record.project);
            // If this takes the place of another one, the check refuses the join.
            tx.put(&record, Expect::Any)?;
        }
        Ok(())
    }

    async fn image_target(&self, image: &ImageRef) -> Result<Target, Problem> {
        self.0.image_target(image).await
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        self.0.images().await
    }

    async fn image(&self, permit: &Permit) -> Result<Image, Problem> {
        permit.require("image.get")?;
        self.0.image(permit).await
    }

    async fn put_image(
        &self,
        permit: &Permit,
        image: PutRequest<ImageSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        permit.require("image.put")?;
        let options = options.permitted_by(permit);
        self.0.put_image(permit, image, options).await
    }

    async fn import_image(
        &self,
        permit: &Permit,
        import: ImportImage,
        bytes: BoxRead,
        options: WriteOptions,
    ) -> Result<Image, Problem> {
        permit.require("image.import")?;
        let options = options.permitted_by(permit);
        self.0.import_image(permit, import, bytes, options).await
    }

    async fn convert_image(
        &self,
        permit: &Permit,
        request: berth_api::ConvertImage,
        options: WriteOptions,
    ) -> Result<Image, Problem> {
        permit.require("image.convert")?;
        permit.require_also(Privilege::ImageRead)?;
        let source = Target::image(request.source.clone(), self.0.deps.node.id);
        permit.require_use(Privilege::ImageRead, &source)?;
        permit.require_use(Privilege::ImageUse, &source)?;
        let pool = self.0.world.pool_target(request.storage.clone())?;
        permit.require_use(Privilege::StorageUse, &pool)?;
        self.0
            .convert_image(permit.image_name()?, request, options)
            .await
    }

    async fn delete_image(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require("image.delete")?;
        let options = options.permitted_by(permit);
        self.0.delete_image(permit, options).await
    }

    async fn pin_images(&self, names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem> {
        self.0.pin_images(names).await
    }

    async fn ensure_image(
        &self,
        image: &ImageRef,
        pin: Sha256,
        storage: &Name,
        sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        self.0.ensure_image(image, pin, storage, sources).await
    }

    async fn raw_image(&self, digest: Sha256, storage: &Name) -> Result<Sha256, Problem> {
        self.0.raw_image(digest, storage).await
    }

    async fn open_content(
        &self,
        permit: &Permit,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        if permit.op() == "image.export" {
            permit.require_also(Privilege::ImageUse)?;
            if name != Some(permit.image_name()?) {
                return Err(Problem::new(
                    ProblemCode::Forbidden,
                    "the permit is for another image",
                ));
            }
        } else {
            // A node reads its next system from an image too.
            (permit.require("node.system")).or_else(|_| permit.require("image.content"))?;
        }
        self.0.open_content(digest, name).await
    }

    async fn volume_target(&self, volume: &VolumeRef, project: &Name) -> Result<Target, Problem> {
        self.0.volume_target(volume, project).await
    }

    async fn volumes(&self, _principal: &Principal) -> Result<Vec<Volume>, Problem> {
        self.0.volumes().await
    }

    async fn volume(&self, permit: &Permit) -> Result<Volume, Problem> {
        permit.require("volume.get")?;
        self.0.volume(permit).await
    }

    async fn put_volume(
        &self,
        permit: &Permit,
        volume: PutRequest<VolumeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        permit.require("volume.put")?;
        let options = options.permitted_by(permit);
        self.0.put_volume(permit, volume, options).await
    }

    async fn delete_volume(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require("volume.delete")?;
        let options = options.permitted_by(permit);
        self.0.delete_volume(permit, options).await
    }

    fn keep_volume(&self, tx: &mut Tx<'_>, volume: KeptVolume) -> Result<(), StoreError> {
        self.0.keep_volume(tx, volume)
    }

    fn let_go(&self, tx: &mut Tx<'_>, volume: VolumeId) -> Result<(), StoreError> {
        Storage::let_go(tx, volume)
    }

    fn has_grown(&self, tx: &mut Tx<'_>, volume: VolumeId, size: GiB) -> Result<(), StoreError> {
        self.0.has_grown(tx, volume, size)
    }

    async fn volume_base(&self, volume: VolumeId) -> Result<Option<VolumeBase>, Problem> {
        self.0.volume_base(volume).await
    }

    fn remember(
        &self,
        tx: &mut Tx<'_>,
        volume: VolumeId,
        identity: GuestIdentity,
    ) -> Result<(), StoreError> {
        Storage::remember(tx, volume, identity)
    }

    async fn remembered(&self, volume: VolumeId) -> Result<Option<GuestIdentity>, Problem> {
        self.0.remembered(volume).await
    }

    async fn pool_target(&self, pool: &Name) -> Result<Target, Problem> {
        self.0.pool_target(pool).await
    }

    async fn pools(&self, _principal: &Principal) -> Result<Vec<StoragePool>, Problem> {
        self.0.pools().await
    }

    async fn pool(&self, permit: &Permit) -> Result<StoragePool, Problem> {
        permit.require("storage.get")?;
        self.0.pool(permit).await
    }

    async fn put_pool(
        &self,
        permit: &Permit,
        pool: PutRequest<StoragePoolSpec>,
        options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        permit.require("storage.put")?;
        let options = options.permitted_by(permit);
        self.0.put_pool(permit, pool, options).await
    }

    async fn delete_pool(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require("storage.delete")?;
        let options = options.permitted_by(permit);
        self.0.delete_pool(permit, options).await
    }

    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        cloud_init: &CloudInitSpec,
        agent: Option<&Path>,
    ) -> Result<Vec<u8>, Problem> {
        let files = match agent {
            Some(directory) => seed::agent_files(directory).await?,
            None => seed::Files::new(),
        };
        seed::build(metadata, cloud_init, files)
    }
}
