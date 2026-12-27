use std::fmt::Debug;

use roost_api::{
    Applied, BackupKeySpec, DeleteQuery, DeviceStatus, ImagePath, ImageSpec, KeyEntry, ListQuery,
    Manifest, ManifestEntry, ManifestImage, Metadata, NamePath, NoBody, NoPath, NodePath, NodeSpec,
    OnRemove, PoolPath, ProblemCode, ProjectQuery, PutKey, PutQuery, PutRequest, RelaySpec,
    Resource, StoragePoolSpec, TokenStatus, VolumeEntry, VolumePath, VolumeSpec, ops::*,
};
use roost_auth::{
    AclSpec, DeviceSpec, GrantSpec, GroupSpec, NodeRef, ProjectSpec, RoleSpec, TokenSpec, UserSpec,
};
use roost_client::{Client, ClientError};
use roost_types::{Labels, Name, Sha256, VolumeRef};
use serde::Serialize;
use serde_json::Value;

use crate::{report::document, run::is_code};

/// Whose the objects of a kind are, which decides what the tag of this manager looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Only the home node's converger may write these, so its tag names no node.
    Fleet,
    /// The converger of every node may have some, so its tag names the node. That of any other
    /// manager does not, and another machine can have made what carries it.
    Node,
}

/// An object without the rest of its status.
#[derive(Clone, Debug)]
pub struct Existing<S> {
    pub metadata: Metadata,
    pub spec: S,
    /// Whether it is there only for the record, as a key is that was deleted or revoked.
    pub deleted: bool,
}

impl<S> Existing<S> {
    pub fn new<T>(object: Resource<S, T>, deleted: impl FnOnce(&T) -> bool) -> Self {
        Self {
            deleted: deleted(&object.status),
            metadata: object.metadata,
            spec: object.spec,
        }
    }
}

pub struct Wanted<B> {
    pub project: Option<Name>,
    pub name: Name,
    pub adopt: bool,
    /// `None` for what has no data.
    pub on_remove: Option<OnRemove>,
    pub body: B,
}

impl<B> Wanted<B> {
    fn new(project: Option<&Name>, name: &Name, adopt: bool, body: B) -> Self {
        Self {
            project: project.cloned(),
            name: name.clone(),
            adopt,
            on_remove: None,
            body,
        }
    }

    /// Whether it is about this object. Most kinds have no project.
    pub fn is(&self, object: &Metadata) -> bool {
        self.name == object.name && (self.project.is_none() || self.project == object.project)
    }
}

/// What is sent to have an object.
pub trait Body<S> {
    fn new(labels: Labels, spec: S) -> Self;
    fn document(&self) -> Value;
}

impl<S: Serialize> Body<S> for PutRequest<S> {
    fn new(labels: Labels, spec: S) -> Self {
        Self { labels, spec }
    }

    fn document(&self) -> Value {
        document(&self.labels, &self.spec)
    }
}

impl<S: Serialize> Body<S> for PutKey<S> {
    fn new(labels: Labels, spec: S) -> Self {
        Self {
            labels,
            spec,
            binding: None,
        }
    }

    fn document(&self) -> Value {
        document(&self.labels, &self.spec)
    }
}

/// A kind of object with the usual three calls.
pub trait Declarable {
    type Spec: Debug + Serialize;
    type Body: Body<Self::Spec> + Clone;

    /// Its field in the manifest.
    const FIELD: &'static str;
    const REACH: Reach;
    /// Joined or logged in, rather than declared: such an object is always there already, and it
    /// outlives its entry.
    const ENROLLED: bool = false;
    /// It holds data that nobody can make again, so it goes only if its last entry said so.
    const HAS_DATA: bool = false;

    fn wanted(manifest: &Manifest) -> Vec<Wanted<Self::Body>>;
    async fn list(client: &Client) -> Result<Vec<Existing<Self::Spec>>, ClientError>;
    async fn put(
        client: &Client,
        name: &Name,
        query: PutQuery,
        body: Self::Body,
    ) -> Result<Applied<Existing<Self::Spec>>, ClientError>;
    async fn delete(client: &Client, name: &Name, query: DeleteQuery) -> Result<(), ClientError>;

    /// Whether the object is in an earlier project of the same name. A list has it as well, and it
    /// is none that a manifest could mean.
    async fn is_left_behind(_: &Client, _: &Metadata) -> Result<bool, ClientError> {
        Ok(false)
    }
}

/// The entries of the manifest have different shapes that say the same.
pub trait Entry<B> {
    fn wanted(&self, name: &Name) -> Wanted<B>;
}

impl<S: Clone> Entry<PutRequest<S>> for ManifestEntry<S> {
    fn wanted(&self, name: &Name) -> Wanted<PutRequest<S>> {
        Wanted::new(None, name, self.adopt, self.put())
    }
}

impl Entry<PutRequest<VolumeSpec>> for VolumeEntry {
    fn wanted(&self, name: &Name) -> Wanted<PutRequest<VolumeSpec>> {
        Wanted {
            on_remove: Some(self.on_remove),
            ..Wanted::new(Some(&self.project), name, self.adopt, self.put())
        }
    }
}

impl<S: Clone> Entry<PutKey<S>> for KeyEntry<S> {
    fn wanted(&self, name: &Name) -> Wanted<PutKey<S>> {
        Wanted::new(None, name, self.adopt, self.put())
    }
}

/// The digest of a local file must have been filled in.
impl Entry<PutRequest<ImageSpec>> for ManifestImage {
    fn wanted(&self, name: &Name) -> Wanted<PutRequest<ImageSpec>> {
        let sha256 = self.sha256.unwrap_or(Sha256::new([0; 32]));
        Wanted::new(None, name, self.adopt, self.put(sha256))
    }
}

macro_rules! declarable {
    ($(
        $kind:ident($spec:ty, $body:ident) = $field:ident $name:literal, $reach:ident $({ $($extra:tt)* })?;
        $list:ident $put:ident $delete:ident, $var:ident => $path:expr, $deleted:expr;
    )*) => {
        $(
            pub struct $kind;

            impl Declarable for $kind {
                type Spec = $spec;
                type Body = $body<$spec>;

                const FIELD: &'static str = $name;
                const REACH: Reach = Reach::$reach;
                $($($extra)*)?

                fn wanted(manifest: &Manifest) -> Vec<Wanted<Self::Body>> {
                    let entries = manifest.$field.iter();
                    entries.map(|(name, entry)| entry.wanted(name)).collect()
                }

                async fn list(client: &Client) -> Result<Vec<Existing<Self::Spec>>, ClientError> {
                    let query = ListQuery {
                        project: None,
                        local: Self::REACH == Reach::Node,
                    };
                    let list = client.call(&$list, NoPath {}, query, NoBody).await?;
                    let existing = |object| Existing::new(object, $deleted);
                    Ok(list.items.into_iter().map(existing).collect())
                }

                async fn put(
                    client: &Client,
                    $var: &Name,
                    query: PutQuery,
                    body: Self::Body,
                ) -> Result<Applied<Existing<Self::Spec>>, ClientError> {
                    let applied = client.call(&$put, $path, query, body).await?;
                    Ok(Applied {
                        changed: applied.changed,
                        object: Existing::new(applied.object, $deleted),
                    })
                }

                async fn delete(
                    client: &Client,
                    $var: &Name,
                    query: DeleteQuery,
                ) -> Result<(), ClientError> {
                    client.call(&$delete, $path, query, NoBody).await.map(|_: NoBody| ())
                }
            }
        )*
    };
}

fn named(name: &Name) -> NamePath {
    NamePath { name: name.clone() }
}

declarable! {
    Projects(ProjectSpec, PutRequest) = projects "projects", Fleet;
    PROJECT_LIST PROJECT_PUT PROJECT_DELETE, name => named(name), |_| false;

    Users(UserSpec, PutRequest) = users "users", Fleet;
    USER_LIST USER_PUT USER_DELETE, name => named(name), |_| false;

    Groups(GroupSpec, PutRequest) = groups "groups", Fleet;
    GROUP_LIST GROUP_PUT GROUP_DELETE, name => named(name), |_| false;

    Roles(RoleSpec, PutRequest) = roles "roles", Fleet;
    ROLE_LIST ROLE_PUT ROLE_DELETE, name => named(name), |_| false;

    Acl(AclSpec, PutRequest) = acl "acl", Fleet;
    ACL_LIST ACL_PUT ACL_DELETE, name => named(name), |_| false;

    Tokens(TokenSpec, PutKey) = tokens "tokens", Fleet;
    TOKEN_LIST TOKEN_PUT TOKEN_DELETE, name => named(name), |token: &TokenStatus| token.revoked;

    Devices(DeviceSpec, PutKey) = devices "devices", Fleet { const ENROLLED: bool = true; };
    DEVICE_LIST DEVICE_PUT DEVICE_DELETE, name => named(name), |device: &DeviceStatus| device.revoked;

    Relays(RelaySpec, PutRequest) = relays "relays", Fleet;
    RELAY_LIST RELAY_PUT RELAY_DELETE, name => named(name), |_| false;

    BackupKeys(BackupKeySpec, PutRequest) = backup_keys "backupKeys", Fleet;
    BACKUP_KEY_LIST BACKUP_KEY_PUT BACKUP_KEY_DELETE, name => named(name), |_| false;

    Nodes(NodeSpec, PutRequest) = nodes "nodes", Fleet { const ENROLLED: bool = true; };
    NODE_LIST NODE_PUT NODE_DELETE, name => NodePath { node: NodeRef::Name(name.clone()) }, |_| false;

    Grants(GrantSpec, PutRequest) = grants "grants", Fleet;
    GRANT_LIST GRANT_PUT GRANT_DELETE, name => named(name), |_| false;

    StoragePools(StoragePoolSpec, PutRequest) = storage_pools "storagePools", Node;
    STORAGE_LIST STORAGE_PUT STORAGE_DELETE, name => PoolPath { pool: name.clone() }, |_| false;

    Images(ImageSpec, PutRequest) = images "images", Node;
    IMAGE_LIST IMAGE_PUT IMAGE_DELETE, name => ImagePath { image: name.clone() }, |_| false;

    Volumes(VolumeSpec, PutRequest) = volumes "volumes", Node {
        const HAS_DATA: bool = true;

        async fn is_left_behind(client: &Client, volume: &Metadata) -> Result<bool, ClientError> {
            let path = VolumePath { volume: VolumeRef::Name(volume.name.clone()) };
            let query = ProjectQuery { project: volume.project.clone() };
            // A name means the one in the project that is there now.
            match client.call(&VOLUME_GET, path, query, NoBody).await {
                Ok(found) => Ok(found.metadata.project_id != volume.project_id),
                Err(error) if is_code(&error, ProblemCode::NotFound) => Ok(true),
                Err(error) => Err(error),
            }
        }
    };
    VOLUME_LIST VOLUME_PUT VOLUME_DELETE, name => VolumePath { volume: VolumeRef::Name(name.clone()) }, |_| false;
}
