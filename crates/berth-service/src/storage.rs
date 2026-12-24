use std::pin::Pin;

use async_trait::async_trait;
use berth_agent_proto::GuestMetadata;
use berth_api::{
    Applied, Image, ImageSpec, Problem, PutRequest, StoragePool, StoragePoolSpec, Volume,
    VolumeSpec,
};
use berth_auth::{Permit, Principal, Target};
use berth_fleet_core::ImageFacts;
use berth_spec::{CloudInitSpec, ImageRef};
use berth_types::{Arch, ImageFormat, Name, NodeId, Sha256, VolumeRef};
use tokio::io::AsyncRead;

use crate::WriteOptions;

pub type BoxRead = Pin<Box<dyn AsyncRead + Send>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportImage {
    pub name: Name,
    pub sha256: Sha256,
    pub format: ImageFormat,
    pub arch: Option<Arch>,
    pub storage: Name,
}

/// Where an image may come from. The digest is checked whatever the source says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSource {
    Url(String),
    Node(NodeId),
}

pub struct ImageContent {
    pub facts: ImageFacts,
    pub bytes: BoxRead,
}

/// Images, volumes and storage pools of this node. Lists return everything, and the caller
/// authorizes each item.
#[async_trait]
pub trait StorageService: Send + Sync {
    async fn image_target(&self, image: &ImageRef) -> Result<Target, Problem>;
    async fn images(&self, principal: &Principal) -> Result<Vec<Image>, Problem>;
    async fn image(&self, permit: &Permit, name: &Name) -> Result<Image, Problem>;
    async fn put_image(
        &self,
        permit: &Permit,
        name: &Name,
        image: PutRequest<ImageSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Image>, Problem>;
    async fn import_image(
        &self,
        permit: &Permit,
        import: ImportImage,
        bytes: BoxRead,
    ) -> Result<Image, Problem>;
    async fn delete_image(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem>;
    /// Returns once the image is verified and local. Concurrent calls share one download.
    async fn ensure_image(
        &self,
        image: &ImageRef,
        storage: &Name,
        sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem>;
    async fn open_content(&self, digest: &Sha256) -> Result<ImageContent, Problem>;

    async fn volume_target(&self, volume: &VolumeRef, project: &Name) -> Result<Target, Problem>;
    async fn volumes(&self, principal: &Principal) -> Result<Vec<Volume>, Problem>;
    async fn volume(&self, permit: &Permit, volume: &VolumeRef) -> Result<Volume, Problem>;
    async fn put_volume(
        &self,
        permit: &Permit,
        project: &Name,
        name: &Name,
        volume: PutRequest<VolumeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem>;
    async fn delete_volume(
        &self,
        permit: &Permit,
        volume: &VolumeRef,
        options: WriteOptions,
    ) -> Result<(), Problem>;

    async fn pool_target(&self, pool: &Name) -> Result<Target, Problem>;
    async fn pools(&self, principal: &Principal) -> Result<Vec<StoragePool>, Problem>;
    async fn pool(&self, permit: &Permit, name: &Name) -> Result<StoragePool, Problem>;
    async fn put_pool(
        &self,
        permit: &Permit,
        name: &Name,
        pool: PutRequest<StoragePoolSpec>,
        options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem>;
    async fn delete_pool(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem>;

    /// A NoCloud seed as an ISO 9660 image.
    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        cloud_init: &CloudInitSpec,
    ) -> Result<Vec<u8>, Problem>;
}
