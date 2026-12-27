use std::fmt::Debug;

use roost_api::{
    AclEntry, Applied, BackupKey, Collection, DeleteQuery, Device, DeviceStatus, Grant, Group,
    Image, ImagePath, ImageSpec, KeyEntry, ListQuery, Manifest, ManifestEntry, ManifestImage,
    Metadata, NamePath, NoBody, NoPath, Node, NodePath, OnRemove, PoolPath, ProblemCode, Project,
    ProjectQuery, PutKey, PutQuery, PutRequest, Relay, Resource, Role, StoragePool, Token,
    TokenStatus, User, Volume, VolumeEntry, VolumePath, VolumeSpec,
};
use roost_auth::NodeRef;
use roost_client::{Client, ClientError};
use roost_types::{Name, Sha256, VolumeRef};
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

pub trait Declarable: Collection<Spec: Debug + Serialize, Body: Clone> {
    fn document(body: &Self::Body) -> Value;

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
        $resource:ident = $field:ident $name:literal, $reach:ident $({ $($extra:tt)* })?;
        $var:ident => $path:expr, $deleted:expr;
    )*) => {
        $(
            impl Declarable for $resource {
                fn document(body: &Self::Body) -> Value {
                    document(&body.labels, &body.spec)
                }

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
                    let list = client.call(&$resource::LIST, NoPath {}, query, NoBody).await?;
                    let existing = |object| Existing::new(object, $deleted);
                    Ok(list.items.into_iter().map(existing).collect())
                }

                async fn put(
                    client: &Client,
                    $var: &Name,
                    query: PutQuery,
                    body: Self::Body,
                ) -> Result<Applied<Existing<Self::Spec>>, ClientError> {
                    let applied = client.call(&$resource::PUT, $path, query, body).await?;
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
                    client.call(&$resource::DELETE, $path, query, NoBody).await.map(|_: NoBody| ())
                }
            }
        )*
    };
}

fn named(name: &Name) -> NamePath {
    NamePath { name: name.clone() }
}

declarable! {
    Project = projects "projects", Fleet; name => named(name), |_| false;
    User = users "users", Fleet; name => named(name), |_| false;
    Group = groups "groups", Fleet; name => named(name), |_| false;
    Role = roles "roles", Fleet; name => named(name), |_| false;
    AclEntry = acl "acl", Fleet; name => named(name), |_| false;
    Token = tokens "tokens", Fleet;
    name => named(name), |token: &TokenStatus| token.revoked;

    Device = devices "devices", Fleet { const ENROLLED: bool = true; };
    name => named(name), |device: &DeviceStatus| device.revoked;

    Relay = relays "relays", Fleet; name => named(name), |_| false;
    BackupKey = backup_keys "backupKeys", Fleet; name => named(name), |_| false;
    Node = nodes "nodes", Fleet { const ENROLLED: bool = true; };
    name => NodePath { node: NodeRef::Name(name.clone()) }, |_| false;

    Grant = grants "grants", Fleet; name => named(name), |_| false;
    StoragePool = storage_pools "storagePools", Node;
    name => PoolPath { pool: name.clone() }, |_| false;

    Image = images "images", Node;
    name => ImagePath { image: name.clone() }, |_| false;

    Volume = volumes "volumes", Node {
        const HAS_DATA: bool = true;

        async fn is_left_behind(client: &Client, volume: &Metadata) -> Result<bool, ClientError> {
            let path = VolumePath { volume: VolumeRef::Name(volume.name.clone()) };
            let query = ProjectQuery { project: volume.project.clone() };
            // A name means the one in the project that is there now.
            match client.call(&Volume::GET, path, query, NoBody).await {
                Ok(found) => Ok(found.metadata.project_id != volume.project_id),
                Err(error) if is_code(&error, ProblemCode::NotFound) => Ok(true),
                Err(error) => Err(error),
            }
        }
    };
    name => VolumePath { volume: VolumeRef::Name(name.clone()) }, |_| false;
}
