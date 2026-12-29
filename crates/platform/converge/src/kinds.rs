use std::fmt::Debug;

use roost_api::{
    AclEntry, Applied, BackupKey, Collection, DeleteQuery, Device, DeviceStatus, Entry, Grant,
    Group, Image, ImagePath, ListQuery, Manifest, Metadata, NamePath, NoBody, NoPath, Node,
    NodePath, OnRemove, OpScope, OpSpec, PoolPath, ProblemCode, Project, ProjectQuery, PutQuery,
    Relay, Resource, Role, StoragePool, Token, TokenStatus, User, Volume, VolumePath,
};
use roost_auth::NodeRef;
use roost_client::{Client, ClientError};
use roost_types::{Name, VolumeRef};
use serde_json::Value;

use crate::{report::document, run::is_code};

/// Whose the objects of a kind are, which decides what the tag of this manager looks like. roostd goes
/// by the scope of the operation as well.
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
    pub fn of(name: &Name, entry: &impl Entry<B>) -> Self {
        Self {
            project: entry.project().cloned(),
            name: name.clone(),
            adopt: entry.adopt(),
            on_remove: entry.on_remove(),
            body: entry.put(),
        }
    }

    /// Whether it is about this object. Most kinds have no project.
    pub fn is(&self, object: &Metadata) -> bool {
        self.name == object.name && (self.project.is_none() || self.project == object.project)
    }
}

const fn reach_of(put: &OpSpec) -> Reach {
    match put.scope {
        OpScope::Home => Reach::Fleet,
        OpScope::Local | OpScope::Host | OpScope::Place | OpScope::Fanout => Reach::Node,
    }
}

pub trait Declarable: Collection<Spec: Debug, Body: Clone> {
    fn document(body: &Self::Body) -> Value;

    const REACH: Reach = reach_of(Self::PUT.spec);
    /// Joined or logged in, rather than declared: such an object is always there already, and it
    /// outlives its entry.
    const ENROLLED: bool = false;

    fn wanted(manifest: &Manifest) -> Vec<Wanted<Self::Body>> {
        let entries = Self::entries(manifest).iter();
        entries
            .map(|(name, entry)| Wanted::of(name, entry))
            .collect()
    }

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
        const {
            assert!(
                !Self::IN_PROJECT,
                "a kind in a project has to ask which project that is"
            )
        };
        Ok(false)
    }
}

/// Every kind says how a name becomes a path, and a key also when it is there only for the record.
macro_rules! declarable {
    (@deleted) => { |_| false };
    (@deleted $deleted:expr) => { $deleted };
    ($(
        $resource:ident $({ $($extra:tt)* })?: $path:expr $(, deleted: $deleted:expr)?;
    )*) => {
        $(
            impl Declarable for $resource {
                fn document(body: &Self::Body) -> Value {
                    document(&body.labels, &body.spec)
                }

                $($($extra)*)?

                async fn list(client: &Client) -> Result<Vec<Existing<Self::Spec>>, ClientError> {
                    let query = ListQuery {
                        project: None,
                        local: Self::REACH == Reach::Node,
                    };
                    let list = client.call(&$resource::LIST, NoPath {}, query, NoBody).await?;
                    let existing =
                        |object| Existing::new(object, declarable!(@deleted $($deleted)?));
                    Ok(list.items.into_iter().map(existing).collect())
                }

                async fn put(
                    client: &Client,
                    name: &Name,
                    query: PutQuery,
                    body: Self::Body,
                ) -> Result<Applied<Existing<Self::Spec>>, ClientError> {
                    let path = $path(name.clone());
                    let applied = client.call(&$resource::PUT, path, query, body).await?;
                    Ok(Applied {
                        changed: applied.changed,
                        object: Existing::new(
                            applied.object,
                            declarable!(@deleted $($deleted)?),
                        ),
                    })
                }

                async fn delete(
                    client: &Client,
                    name: &Name,
                    query: DeleteQuery,
                ) -> Result<(), ClientError> {
                    let path = $path(name.clone());
                    client.call(&$resource::DELETE, path, query, NoBody).await.map(|_: NoBody| ())
                }
            }
        )*
    };
}

fn named(name: Name) -> NamePath {
    NamePath { name }
}

declarable! {
    Project: named;
    User: named;
    Group: named;
    Role: named;
    AclEntry: named;
    Token: named, deleted: |token: &TokenStatus| token.revoked;
    Device { const ENROLLED: bool = true; }: named, deleted: |device: &DeviceStatus| device.revoked;
    Relay: named;
    BackupKey: named;
    Node { const ENROLLED: bool = true; }: |name| NodePath { node: NodeRef::Name(name) };
    Grant: named;
    StoragePool: |pool| PoolPath { pool };
    Image: |image| ImagePath { image };
    Volume {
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
    }: |name| VolumePath { volume: VolumeRef::Name(name) };
}
