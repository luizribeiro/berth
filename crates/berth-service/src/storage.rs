use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
};

use async_trait::async_trait;
use berth_api::{
    Applied, Image, ImageSpec, Problem, PutRequest, StoragePool, StoragePoolSpec, Volume,
    VolumeSpec,
};
use berth_auth::{Permit, Principal, Target};
use berth_fleet_core::ImageFacts;
use berth_spec::{CloudInitSpec, ImageRef};
use berth_types::{Arch, GuestMetadata, ImageFormat, Name, NodeId, Sha256, VolumeRef};
use tokio::io::AsyncRead;

use crate::WriteOptions;

pub type BoxRead = Pin<Box<dyn AsyncRead + Send>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportImage {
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
    async fn image(&self, permit: &Permit) -> Result<Image, Problem>;
    async fn put_image(
        &self,
        permit: &Permit,
        image: PutRequest<ImageSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Image>, Problem>;
    async fn import_image(
        &self,
        permit: &Permit,
        import: ImportImage,
        bytes: BoxRead,
        options: WriteOptions,
    ) -> Result<Image, Problem>;
    async fn delete_image(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;
    /// What the names mean on this node right now. `NotFound` if one of them means nothing.
    async fn pin_images(&self, names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem>;
    /// Returns once the image is verified and local. Concurrent calls share one download.
    ///
    /// A named image comes with the digest that the request was signed for. `PinMismatch` if neither
    /// this node nor the peer that has the content knows it by that name.
    async fn ensure_image(
        &self,
        image: &ImageRef,
        pin: Sha256,
        storage: &Name,
        sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem>;
    /// For another node. `name` is what that node knows the content by, and must match.
    async fn open_content(
        &self,
        permit: &Permit,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem>;

    async fn volume_target(&self, volume: &VolumeRef, project: &Name) -> Result<Target, Problem>;
    async fn volumes(&self, principal: &Principal) -> Result<Vec<Volume>, Problem>;
    async fn volume(&self, permit: &Permit) -> Result<Volume, Problem>;
    async fn put_volume(
        &self,
        permit: &Permit,
        volume: PutRequest<VolumeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem>;
    async fn delete_volume(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;

    async fn pool_target(&self, pool: &Name) -> Result<Target, Problem>;
    async fn pools(&self, principal: &Principal) -> Result<Vec<StoragePool>, Problem>;
    async fn pool(&self, permit: &Permit) -> Result<StoragePool, Problem>;
    async fn put_pool(
        &self,
        permit: &Permit,
        pool: PutRequest<StoragePoolSpec>,
        options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem>;
    async fn delete_pool(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;

    /// A NoCloud seed as an ISO 9660 image.
    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        cloud_init: &CloudInitSpec,
    ) -> Result<Vec<u8>, Problem>;
}
