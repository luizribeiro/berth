use roost_auth::{ScopePath, SignerId, Subject};
use roost_types::{
    BackupId, Epoch, InviteId, Name, OperationId, Sha256, UnixMillis, VmId, VmRef, VolumeRef,
};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

pub use roost_auth::NodeRef;

pub trait PathParams {
    const NAMES: &'static [&'static str];

    fn values(&self) -> Vec<(&'static str, String)>;
    fn schemas(generator: &mut SchemaGenerator) -> Vec<(&'static str, Schema)>;
}

macro_rules! path_params {
    ($($type:ident { $($field:ident: $field_type:ty),* })*) => {
        $(
            #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
            pub struct $type { $(pub $field: $field_type,)* }

            impl PathParams for $type {
                const NAMES: &'static [&'static str] = &[$(stringify!($field)),*];

                fn values(&self) -> Vec<(&'static str, String)> {
                    vec![$((stringify!($field), self.$field.to_string())),*]
                }

                fn schemas(_generator: &mut SchemaGenerator) -> Vec<(&'static str, Schema)> {
                    vec![$((stringify!($field), _generator.subschema_for::<$field_type>())),*]
                }
            }
        )*
    };
}

path_params! {
    NoPath {}
    VmPath { vm: VmRef }
    VolumePath { volume: VolumeRef }
    NamePath { name: Name }
    ImagePath { image: Name }
    PoolPath { pool: Name }
    NodePath { node: NodeRef }
    DigestPath { sha256: Sha256 }
    InvitePath { invite: InviteId }
    KeyPath { key: SignerId }
    OperationPath { operation: OperationId }
    BackupPath { node: NodeRef, backup: BackupId }
}

macro_rules! from_name {
    ($(|$name:ident| $type:ident { $($field:tt)* })*) => {
        $(
            impl From<Name> for $type {
                fn from($name: Name) -> Self {
                    Self { $($field)* }
                }
            }
        )*
    };
}

from_name! {
    |name| NamePath { name }
    |name| NodePath { node: NodeRef::Name(name) }
    |pool| PoolPath { pool }
    |image| ImagePath { image }
    |name| VolumePath { volume: VolumeRef::Name(name) }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportQuery {
    /// The digest from image.get. Refuse if the name now refers to other content.
    pub sha256: Sha256,
}

macro_rules! query {
    ($($(#[$doc:meta])* $type:ident { $($(#[$field_doc:meta])* $field:ident: $field_type:ty,)* })*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
            #[serde(rename_all = "camelCase", deny_unknown_fields, default)]
            pub struct $type { $($(#[$field_doc])* pub $field: $field_type,)* }
        )*
    };
}

query! {
    NoQuery {}
    /// Resolves a name in the path. The default project is used when absent.
    ProjectQuery {
        project: Option<Name>,
    }
    ListQuery {
        project: Option<Name>,
        /// Answer for this node only, without asking the others.
        local: bool,
    }
    PutQuery {
        project: Option<Name>,
        /// Return the result without storing it.
        dry_run: bool,
        /// Take over an object of another manager.
        force: bool,
        /// Take over an object that has no manager.
        adopt: bool,
        /// Give the object up: only its manager is removed.
        release: bool,
    }
    DeleteQuery {
        project: Option<Name>,
        dry_run: bool,
        /// Delete an object of another manager.
        force: bool,
    }
    RevokeQuery {
        /// Tell whether the key is still valid without revoking it.
        dry_run: bool,
        /// Also a key that the fleet never had. That takes back an approval that nobody has used
        /// yet. Without this, such an id is an error, because it may be a wrong one.
        unused: bool,
    }
    DeleteVmQuery {
        project: Option<Name>,
        /// Power off instead of waiting for the guest.
        force: bool,
        /// Keep the disks that were created with the VM.
        keep_volumes: bool,
        /// Delete a VM of another manager.
        override_manager: bool,
    }
    PowerQuery {
        project: Option<Name>,
        /// Skip the graceful steps.
        force: bool,
        /// How long the guest may take to shut down, from 0 to 3600, instead of what the VM says. It
        /// also shortens a stop that is under way, and never makes one longer.
        timeout_seconds: Option<u32>,
    }
    ConsoleQuery {
        project: Option<Name>,
        /// Send this much of the recorded output first.
        replay_bytes: Option<u32>,
    }
    LogQuery {
        project: Option<Name>,
        /// The run before, such as the one that ended when the node started the VM again.
        previous: bool,
    }
    ExecQuery {
        project: Option<Name>,
        /// A [`roost_types::ExecRequest`] as JSON. Part of the URL, so the proof and the audit log
        /// cover it.
        request: String,
    }
    ConnectQuery {
        project: Option<Name>,
        port: u16,
    }
    ImportQuery {
        sha256: Option<Sha256>,
        /// `qcow2` or `raw`; never guessed.
        format: Option<roost_types::ImageFormat>,
        arch: Option<roost_types::Arch>,
        storage: Option<Name>,
        /// Take over an image that has no manager.
        adopt: bool,
        /// Take over an image of another manager.
        force: bool,
    }
    ContentQuery {
        /// Only if this node also knows the content by this name.
        image: Option<Name>,
    }
    BackupQuery {
        project: Option<Name>,
        /// Only those of this VM.
        vm: Option<VmId>,
        /// Answer for this node only, without asking the others.
        local: bool,
    }
    OperationQuery {
        /// The node that runs the operation. The answering node when absent.
        node: Option<NodeRef>,
    }
    SettingsQuery {
        /// Also with what this node says. It answers itself.
        node: Option<NodeRef>,
    }
    EffectiveQuery {
        path: Option<ScopePath>,
        user: Option<Name>,
        token: Option<Name>,
    }
    RosterQuery {
        /// Return the changes that follow this sequence number.
        after: u64,
        /// The epoch in which `after` counts. The first one when absent.
        epoch: Option<Epoch>,
    }
    EventQuery {
        project: Option<Name>,
        since: Option<u64>,
    }
    AuditQuery {
        since: Option<UnixMillis>,
        limit: Option<u32>,
        denied: bool,
        local: bool,
    }
}

impl AuditQuery {
    const MAX_PAGE: u32 = 1000;

    /// How many records an answer has, before those that share a time with its last one.
    pub fn page_size(&self) -> u32 {
        self.limit
            .unwrap_or(Self::MAX_PAGE)
            .clamp(1, Self::MAX_PAGE)
    }
}

impl EffectiveQuery {
    /// Whom the caller asks about, or `None` for itself.
    pub fn subject(&self) -> Option<Subject> {
        self.user
            .clone()
            .map(Subject::User)
            .or_else(|| self.token.clone().map(Subject::Token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Collection, Image, Node, Project, StoragePool, Volume};

    #[test]
    fn a_name_gives_the_path_of_its_object() {
        let name: Name = "attic".parse().unwrap();
        let paths = [
            Project::GET.path(&NamePath::from(name.clone())),
            Node::GET.path(&NodePath::from(name.clone())),
            StoragePool::GET.path(&PoolPath::from(name.clone())),
            Image::GET.path(&ImagePath::from(name.clone())),
            Volume::GET.path(&VolumePath::from(name)),
        ];
        let expected = [
            "/v1/access/projects/attic",
            "/v1/nodes/attic",
            "/v1/storage-pools/attic",
            "/v1/images/attic",
            "/v1/volumes/attic",
        ];
        assert_eq!(paths, expected);
    }
}
