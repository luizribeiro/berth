use std::path::PathBuf;

use berth_types::{InstanceName, Name};

/// Exists only inside a guest.
pub const GUEST_SOCKET: &str = "/run/berth/guest-api.sock";

/// Everything the choice depends on, so it can be tested without an environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionInput {
    /// `--context` or `BERTH_CONTEXT`.
    pub context: Option<Name>,
    /// `--instance` or `BERTH_INSTANCE`.
    pub instance: Option<InstanceName>,
    pub current_context: Option<Name>,
    pub guest_socket_exists: bool,
    /// The user's runtime directory.
    pub runtime_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    Context(Name),
    Guest,
    Socket(PathBuf),
}

/// The first that applies: a named context, the guest socket, a named instance, the current
/// context, the system's socket.
pub fn select(_input: &SelectionInput) -> Selection {
    todo!()
}
