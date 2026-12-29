use roost_types::{Arch, ImageFormat, Name, NodeId, Sha256, UnixMillis, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Applied, Bytes, ContentQuery, DeleteQuery, DigestPath, ExportQuery, ImagePath, ImportQuery,
    List, ListQuery, NoBody, NoPath, NoQuery, ProjectQuery, PutQuery, PutRequest, Resource,
    StoredObject,
    declare::ops,
    lenient::open_enum,
    payload::json_payload,
    validate::{IMAGE, url, validate},
};

pub type Image = Resource<ImageSpec, ImageStatus>;

ops! {
    collection: Image(ImageSpec, ImagePath, ProjectQuery, PutRequest) in images
        [IMAGE_LIST, IMAGE_GET, IMAGE_PUT, IMAGE_DELETE],
    target: Image, runs_on: Local, guests: Never;

    /// List images
    IMAGE_LIST: "image.list" Get "/v1/images"
        (NoPath, ListQuery, NoBody) -> List<Image>
        { requires: ImageRead, runs_on: Fanout }

    /// Show an image
    IMAGE_GET: "image.get" Get "/v1/images/{image}"
        (ImagePath, ProjectQuery, NoBody) -> Image
        { requires: ImageRead }

    /// Create or replace an image
    IMAGE_PUT: "image.put" Put "/v1/images/{image}"
        (ImagePath, PutQuery, PutRequest<ImageSpec>) -> Applied<Image>
        {
            requires: ImageImport,
            uses: [
                On(StoredObject::Pool),
                Outside(ImageUse on "another image with the same content, when the request has no URL and \
                    the image does not have this content yet; without it the answer is that the \
                    content is not here"),
                Outside(StorageModify on "the storage pool that is written, when the URL leads to a \
                    private address and the node does not name the host in `images.privateHosts`; \
                    without it the request is accepted and the download fails"),
            ],
            shown_by: IMAGE_GET,
            manifest: "images",
        }

    /// Delete an image
    IMAGE_DELETE: "image.delete" Delete "/v1/images/{image}"
        (ImagePath, DeleteQuery, NoBody) -> NoBody
        { requires: ImageDelete, success: 204, manifest: "images" }

    /// Upload an image
    IMAGE_IMPORT: "image.import" Post "/v1/images/{image}/content"
        (ImagePath, ImportQuery, Bytes) -> Image
        {
            requires: ImageImport,
            uses: [On(StoredObject::Pool)],
            success: 201,
            version: Optional,
            shown_by: IMAGE_GET,
            manifest: "images",
        }

    /// Convert a pinned local image into a new name without overwriting anything
    IMAGE_CONVERT: "image.convert" Post "/v1/images/{image}/convert"
        (ImagePath, NoQuery, ConvertImage) -> Image
        {
            requires: ImageImport,
            uses: [Every(StoredObject)],
            success: 201,
            shown_by: IMAGE_GET,
            not_in_manifest: "An operation or a copy is not a state.",
        }

    /// Download a named image at its expected digest
    IMAGE_EXPORT: "image.export" Get "/v1/images/{image}/content"
        (ImagePath, ExportQuery, NoBody) -> Bytes
        { requires: ImageRead, uses: [OnTarget(ImageUse)] }

    /// Download an image to another node
    IMAGE_CONTENT: "image.content" Get "/v1/images/by-digest/{sha256}/content"
        (DigestPath, ContentQuery, NoBody) -> Bytes
        { requires: NodeRpc, caller: Node }
}

validate! {
    ImageSpec: |image, issues| {
        if let Some(address) = &image.url {
            url(issues, "url", address, IMAGE);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConvertImage {
    /// A local image that the caller can read and use.
    pub source: Name,
    /// Expected digest of the original bytes.
    pub sha256: Sha256,
    /// Format of the new image.
    pub format: ImageFormat,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageSpec {
    /// Where to download the image. Absent for an image that was uploaded.
    #[serde(default)]
    pub url: Option<String>,
    pub sha256: Sha256,
    /// Never guessed from the content.
    pub format: ImageFormat,
    #[serde(default)]
    pub arch: Option<Arch>,
    #[serde(default = "Name::default_storage")]
    pub storage: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ImageStatus {
    pub state: ImageState,
    pub node: NodeId,
    /// In bytes.
    pub size: u64,
    /// In bytes.
    pub virtual_size: u64,
    pub imported_at: Option<UnixMillis>,
    pub used_by: Vec<VmId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    remote = "Self"
)]
pub enum ImageState {
    Pending,
    Downloading { received: u64 },
    Verifying,
    Ready,
    Failed { reason: String },
    Unknown,
}

open_enum!(ImageState);

json_payload!(nothing to check: ConvertImage);
