use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

use async_trait::async_trait;
use berth_api::{
    Applied, Image, ImageSpec, Problem, PutRequest, StoragePool, StoragePoolSpec, Vm, Volume,
    VolumeSpec,
};
use berth_auth::{Permit, Principal, Target};
use berth_fleet_core::ImageFacts;
use berth_ops::host_problem;
use berth_privd_proto::{HostReply, HostRequest, RefusalKind};
use berth_service::{
    BoxRead, Deps, ImageContent, ImageSource, ImportImage, StorageService, WriteOptions,
};
use berth_spec::{CloudInitSpec, ImageRef};
use berth_types::{GuestMetadata, Name, Sha256, UnixMillis, VolumeRef};

use crate::{
    seed,
    turns::Turns,
    world::{Services, World},
};

pub struct Storage {
    pub deps: Deps,
    pub world: Box<dyn World>,
    /// By the project and the name of the volume.
    pub volumes: Turns<String>,
}

/// Lets work outlive the request that began it.
pub struct Handle(pub Arc<Storage>);

pub fn new(deps: Deps) -> Arc<dyn StorageService> {
    let world = Box::new(Services(deps.clone()));
    let storage = Storage::new(deps, world);
    tokio::spawn(run(Arc::downgrade(&storage)));
    Arc::new(Handle(storage))
}

/// Finishes what the last berthd began.
async fn run(storage: Weak<Storage>) {
    let Some(storage) = storage.upgrade() else {
        return;
    };
    if let Err(problem) = storage.resume().await {
        tracing::error!(%problem, "cannot go on with volumes");
    }
}

impl Storage {
    pub fn new(deps: Deps, world: Box<dyn World>) -> Arc<Self> {
        Arc::new(Self {
            deps,
            world,
            volumes: Turns::default(),
        })
    }

    pub fn now(&self) -> UnixMillis {
        self.deps.clock.now()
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

    pub async fn resume(&self) -> Result<(), Problem> {
        self.resume_volumes().await
    }

    pub async fn vms(&self) -> Result<Vec<Vm>, Problem> {
        self.world.vms().await
    }
}

#[async_trait]
impl StorageService for Handle {
    async fn image_target(&self, _image: &ImageRef) -> Result<Target, Problem> {
        Err(Problem::not_implemented("storage.image_target"))
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        Err(Problem::not_implemented("storage.images"))
    }

    async fn image(&self, permit: &Permit) -> Result<Image, Problem> {
        permit.require("image.get")?;
        Err(Problem::not_implemented("storage.image"))
    }

    async fn put_image(
        &self,
        permit: &Permit,
        _image: PutRequest<ImageSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        permit.require("image.put")?;
        Err(Problem::not_implemented("storage.put_image"))
    }

    async fn import_image(
        &self,
        permit: &Permit,
        _import: ImportImage,
        _bytes: BoxRead,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        permit.require("image.import")?;
        Err(Problem::not_implemented("storage.import_image"))
    }

    async fn delete_image(&self, permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        permit.require("image.delete")?;
        Err(Problem::not_implemented("storage.delete_image"))
    }

    async fn pin_images(&self, _names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem> {
        Err(Problem::not_implemented("storage.pin_images"))
    }

    async fn ensure_image(
        &self,
        _image: &ImageRef,
        _pin: Sha256,
        _storage: &Name,
        _sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        Err(Problem::not_implemented("storage.ensure_image"))
    }

    async fn open_content(
        &self,
        permit: &Permit,
        _digest: &Sha256,
        _name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        permit.require("image.content")?;
        Err(Problem::not_implemented("storage.open_content"))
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
        self.0.put_volume(permit, volume, options).await
    }

    async fn delete_volume(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require("volume.delete")?;
        self.0.delete_volume(permit, options).await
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
        self.0.put_pool(permit, pool, options).await
    }

    async fn delete_pool(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require("storage.delete")?;
        self.0.delete_pool(permit, options).await
    }

    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        cloud_init: &CloudInitSpec,
    ) -> Result<Vec<u8>, Problem> {
        seed::build(metadata, cloud_init)
    }
}
