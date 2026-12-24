use std::sync::Arc;

use async_trait::async_trait;
use berth_agent_proto::GuestMetadata;
use berth_api::{
    Applied, Image, ImageSpec, Problem, PutRequest, StoragePool, StoragePoolSpec, Volume,
    VolumeSpec,
};
use berth_auth::{Permit, Principal, Target};
use berth_fleet_core::ImageFacts;
use berth_service::{
    BoxRead, Deps, ImageContent, ImageSource, ImportImage, StorageService, WriteOptions,
};
use berth_spec::{CloudInitSpec, ImageRef};
use berth_types::{Name, Sha256, VolumeRef};

struct Storage {
    _deps: Deps,
}

pub fn new(deps: Deps) -> Arc<dyn StorageService> {
    Arc::new(Storage { _deps: deps })
}

#[async_trait]
impl StorageService for Storage {
    async fn image_target(&self, _image: &ImageRef) -> Result<Target, Problem> {
        Err(Problem::not_implemented("storage.image_target"))
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        Err(Problem::not_implemented("storage.images"))
    }

    async fn image(&self, _permit: &Permit, _name: &Name) -> Result<Image, Problem> {
        Err(Problem::not_implemented("storage.image"))
    }

    async fn put_image(
        &self,
        _permit: &Permit,
        _name: &Name,
        _image: PutRequest<ImageSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        Err(Problem::not_implemented("storage.put_image"))
    }

    async fn import_image(
        &self,
        _permit: &Permit,
        _import: ImportImage,
        _bytes: BoxRead,
    ) -> Result<Image, Problem> {
        Err(Problem::not_implemented("storage.import_image"))
    }

    async fn delete_image(
        &self,
        _permit: &Permit,
        _name: &Name,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("storage.delete_image"))
    }

    async fn ensure_image(
        &self,
        _image: &ImageRef,
        _storage: &Name,
        _sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        Err(Problem::not_implemented("storage.ensure_image"))
    }

    async fn open_content(&self, _digest: &Sha256) -> Result<ImageContent, Problem> {
        Err(Problem::not_implemented("storage.open_content"))
    }

    async fn volume_target(&self, _volume: &VolumeRef, _project: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("storage.volume_target"))
    }

    async fn volumes(&self, _principal: &Principal) -> Result<Vec<Volume>, Problem> {
        Err(Problem::not_implemented("storage.volumes"))
    }

    async fn volume(&self, _permit: &Permit, _volume: &VolumeRef) -> Result<Volume, Problem> {
        Err(Problem::not_implemented("storage.volume"))
    }

    async fn put_volume(
        &self,
        _permit: &Permit,
        _project: &Name,
        _name: &Name,
        _volume: PutRequest<VolumeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        Err(Problem::not_implemented("storage.put_volume"))
    }

    async fn delete_volume(
        &self,
        _permit: &Permit,
        _volume: &VolumeRef,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("storage.delete_volume"))
    }

    async fn pool_target(&self, _pool: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("storage.pool_target"))
    }

    async fn pools(&self, _principal: &Principal) -> Result<Vec<StoragePool>, Problem> {
        Err(Problem::not_implemented("storage.pools"))
    }

    async fn pool(&self, _permit: &Permit, _name: &Name) -> Result<StoragePool, Problem> {
        Err(Problem::not_implemented("storage.pool"))
    }

    async fn put_pool(
        &self,
        _permit: &Permit,
        _name: &Name,
        _pool: PutRequest<StoragePoolSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        Err(Problem::not_implemented("storage.put_pool"))
    }

    async fn delete_pool(
        &self,
        _permit: &Permit,
        _name: &Name,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("storage.delete_pool"))
    }

    async fn build_seed(
        &self,
        _metadata: &GuestMetadata,
        _cloud_init: &CloudInitSpec,
    ) -> Result<Vec<u8>, Problem> {
        Err(Problem::not_implemented("storage.build_seed"))
    }
}
