use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    pin::Pin,
};

use async_trait::async_trait;
use roost_api::{
    Applied, Image, ImageSpec, Problem, PutRequest, StoragePool, StoragePoolSpec, Volume,
    VolumeSpec,
};
use roost_auth::{OwnerChain, Permit, Principal, Target};
use roost_fleet_core::ImageFacts;
use roost_spec::{CloudInitSpec, GuestIdentity, ImageRef};
use roost_store::{StoreError, Tx};
use roost_types::{
    Arch, GiB, GuestMetadata, ImageFormat, Name, NodeId, Sha256, UniqueName, VmId, VolumeId,
    VolumeRef,
};
use tokio::io::AsyncRead;

use crate::{WriteOptions, projects::ProjectsAfterJoin};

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

/// The image under a volume, which cannot be read without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeBase {
    pub digest: Sha256,
    pub format: ImageFormat,
}

/// A disk that was made for a VM and outlives its place there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptVolume {
    pub id: VolumeId,
    pub vm: VmId,
    pub project: UniqueName,
    /// The volume gets another name if this one is taken.
    pub name: Name,
    pub storage: Name,
    pub size: GiB,
    pub base: Option<VolumeBase>,
    /// Who answers for the VM answers for the volume.
    pub chain: OwnerChain,
    /// What a system on the disk knows of the VM, as in [`StorageService::remember`]. Absent if the VM
    /// never ran.
    pub identity: Option<GuestIdentity>,
}

/// Images, volumes and storage pools of this node. Lists return everything, and the caller
/// authorizes each item.
#[cfg_attr(feature = "testing", roost_test_double::double(TestStorage))]
#[async_trait]
pub trait StorageService: Send + Sync {
    /// Finds the project of each volume again. Part of the step in which the node joins another
    /// fleet, which [`ProjectsAfterJoin::check`] can still refuse.
    fn join_fleet(
        &self,
        tx: &mut Tx<'_>,
        projects: &mut ProjectsAfterJoin<'_>,
    ) -> Result<(), StoreError>;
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
    async fn convert_image(
        &self,
        _permit: &Permit,
        _request: roost_api::ConvertImage,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        Err(Problem::not_implemented("image conversion"))
    }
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
    /// For provisioning after `ensure_image`. Returns a verified raw image of the same disk.
    async fn raw_image(&self, _digest: Sha256, _storage: &Name) -> Result<Sha256, Problem> {
        Err(Problem::not_implemented("image materialization"))
    }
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

    /// Gives a disk of a VM a record of its own, in the step in which the VM gives up the right to
    /// delete it. The VM still has it attached. Repeating this changes nothing.
    fn keep_volume(&self, _tx: &mut Tx<'_>, _volume: KeptVolume) -> Result<(), StoreError> {
        Err(Problem::not_implemented("keeping the volumes of a VM").into())
    }
    /// The VM that such a volume came from does not have it any more.
    fn let_go(&self, _tx: &mut Tx<'_>, _volume: VolumeId) -> Result<(), StoreError> {
        Ok(())
    }
    /// A VM has made a volume larger that it has as a disk, in the step in which it says so itself.
    fn has_grown(&self, _tx: &mut Tx<'_>, _volume: VolumeId, _size: GiB) -> Result<(), StoreError> {
        Err(Problem::not_implemented("growing the volumes of a VM").into())
    }
    /// What [`Self::keep_volume`] said about the volume.
    async fn volume_base(&self, _volume: VolumeId) -> Result<Option<VolumeBase>, Problem> {
        Ok(None)
    }

    /// Notes what the system on the volume knows of the VM that it ran in last, for the next one that
    /// boots from it. Nothing happens if there is no such volume.
    fn remember(
        &self,
        tx: &mut Tx<'_>,
        volume: VolumeId,
        identity: GuestIdentity,
    ) -> Result<(), StoreError>;
    /// What [`Self::remember`] noted last.
    async fn remembered(&self, volume: VolumeId) -> Result<Option<GuestIdentity>, Problem>;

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

    /// A NoCloud seed as an ISO 9660 image. It installs the guest agent from the directory `agent`.
    async fn build_seed(
        &self,
        metadata: &GuestMetadata,
        cloud_init: &CloudInitSpec,
        agent: Option<&Path>,
    ) -> Result<Vec<u8>, Problem>;
}
