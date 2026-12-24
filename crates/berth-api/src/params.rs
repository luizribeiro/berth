use berth_auth::ScopePath;
use berth_auth::Subject;
use berth_types::{InviteId, Name, OperationId, Sha256, UnixMillis, VmRef, VolumeRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use berth_auth::NodeRef;

pub trait PathParams {
    const NAMES: &'static [&'static str];

    fn values(&self) -> Vec<(&'static str, String)>;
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
    OperationPath { operation: OperationId }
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
    }
    DeleteQuery {
        project: Option<Name>,
        dry_run: bool,
        force: bool,
    }
    DeleteVmQuery {
        project: Option<Name>,
        /// Power off instead of waiting for the guest.
        force: bool,
        /// Keep the disks that were created with the VM.
        keep_volumes: bool,
    }
    PowerQuery {
        project: Option<Name>,
        /// Skip the graceful steps.
        force: bool,
        timeout_seconds: Option<u32>,
    }
    ConsoleQuery {
        project: Option<Name>,
        /// Send this much of the recorded output first.
        replay_bytes: Option<u32>,
    }
    ExecQuery {
        project: Option<Name>,
        /// A [`berth_types::ExecRequest`] as JSON. Part of the URL, so the proof and the audit log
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
        format: Option<berth_types::ImageFormat>,
        arch: Option<berth_types::Arch>,
        storage: Option<Name>,
    }
    EffectiveQuery {
        path: Option<ScopePath>,
        user: Option<Name>,
        token: Option<Name>,
    }
    RosterQuery {
        /// Return the changes that follow this sequence number.
        after: u64,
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

impl EffectiveQuery {
    /// Whom the caller asks about, or `None` for itself.
    pub fn subject(&self) -> Option<Subject> {
        self.user
            .clone()
            .map(Subject::User)
            .or_else(|| self.token.clone().map(Subject::Token))
    }
}
