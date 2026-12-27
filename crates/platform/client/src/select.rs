use std::path::{Path, PathBuf};

use berth_types::{InstanceName, Name};

use crate::{ClientError, ContextStore};

/// Exists only inside a guest. Its directory is not the one of [`SYSTEM_SOCKET`], where the daemon
/// of a berth that runs inside the guest may write.
pub const GUEST_SOCKET: &str = "/run/berth-guest/api.sock";
/// The daemon that runs as a system service.
pub const SYSTEM_SOCKET: &str = "/run/berth/api.sock";

/// A stale context can redirect an instance to another fleet, so both selectors
/// must come from the same generation of variables.
pub fn place_variables(present: impl Fn(&str) -> bool) -> [&'static str; 2] {
    let current = ["ROOST_CONTEXT", "ROOST_INSTANCE"];
    let legacy = ["BERTH_CONTEXT", "BERTH_INSTANCE"];
    if current.into_iter().any(&present) || !legacy.into_iter().any(present) {
        current
    } else {
        legacy
    }
}

pub fn relay_variable() -> &'static str {
    if std::env::var_os("ROOST_RELAY_ONLY").is_none()
        && std::env::var_os("BERTH_RELAY_ONLY").is_some()
    {
        "BERTH_RELAY_ONLY"
    } else {
        "ROOST_RELAY_ONLY"
    }
}

/// Everything the choice depends on, so it can be tested without an environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionInput {
    /// `--context` or `ROOST_CONTEXT`.
    pub context: Option<Name>,
    /// `--instance` or `ROOST_INSTANCE`.
    pub instance: Option<InstanceName>,
    /// Whether the instance is from the command itself. A guest's variable must not lead away from the
    /// host's API, but somebody who names an instance means it.
    pub is_instance_typed: bool,
    pub current_context: Option<Name>,
    pub guest_socket_exists: bool,
    /// The user's runtime directory.
    pub runtime_dir: Option<PathBuf>,
}

impl SelectionInput {
    /// Adds what the environment says to what the user asked for.
    pub fn detect(
        context: Option<Name>,
        instance: Option<InstanceName>,
        contexts: &ContextStore,
    ) -> Result<Self, ClientError> {
        Ok(Self {
            context,
            instance,
            is_instance_typed: false,
            current_context: contexts.current()?,
            guest_socket_exists: Path::new(GUEST_SOCKET).exists(),
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    Context(Name),
    Guest,
    Socket(PathBuf),
}

/// The first that applies: a named context, an instance named in the command, the guest socket, the
/// instance of the variable, the current context, the platform's default local socket.
pub fn select(input: &SelectionInput) -> Result<Selection, ClientError> {
    if let Some(context) = &input.context {
        return Ok(Selection::Context(context.clone()));
    }
    if input.guest_socket_exists && !input.is_instance_typed {
        return Ok(Selection::Guest);
    }
    if input.instance.is_none()
        && let Some(context) = &input.current_context
    {
        return Ok(Selection::Context(context.clone()));
    }
    #[cfg(target_os = "macos")]
    {
        berth_darwin_runtime::api_socket(input.runtime_dir.as_deref(), input.instance.as_ref())
            .map(Selection::Socket)
            .map_err(|error| berth_transport::DialError::Config(error.to_string()).into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Some(instance) = &input.instance else {
            return Ok(Selection::Socket(SYSTEM_SOCKET.into()));
        };
        let runtime_dir = input.runtime_dir.as_ref().ok_or_else(|| {
            ClientError::Context(format!(
                "XDG_RUNTIME_DIR is not set, so the socket of instance {instance} is unknown"
            ))
        })?;
        let runtime = runtime_dir.join("berth").join(instance.as_str());
        Ok(Selection::Socket(runtime.join("api.sock")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_choice_yields_to_the_ones_before_it() {
        let mut input = SelectionInput {
            context: Some("named".parse().unwrap()),
            instance: Some("dev".parse().unwrap()),
            is_instance_typed: true,
            current_context: Some("current".parse().unwrap()),
            guest_socket_exists: true,
            runtime_dir: Some("/run/user/1000".into()),
        };
        let context = |name: &str| Selection::Context(name.parse().unwrap());
        assert_eq!(select(&input).unwrap(), context("named"));
        input.context = None;
        let dev = Selection::Socket("/run/user/1000/berth/dev/api.sock".into());
        assert_eq!(select(&input).unwrap(), dev);
        input.is_instance_typed = false;
        assert_eq!(select(&input).unwrap(), Selection::Guest);
        input.guest_socket_exists = false;
        assert_eq!(select(&input).unwrap(), dev);
        input.instance = None;
        assert_eq!(select(&input).unwrap(), context("current"));
        input.current_context = None;
        #[cfg(target_os = "macos")]
        let expected = "/run/user/1000/berth/default/api.sock";
        #[cfg(not(target_os = "macos"))]
        let expected = SYSTEM_SOCKET;
        assert_eq!(select(&input).unwrap(), Selection::Socket(expected.into()));
    }

    #[test]
    fn the_daemon_inside_a_guest_cannot_write_beside_the_socket_of_the_agent() {
        let directory = |socket| Path::new(socket).parent().unwrap();
        assert_ne!(directory(GUEST_SOCKET), directory(SYSTEM_SOCKET));
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn an_instance_without_a_runtime_directory_is_not_silently_the_system() {
        let input = SelectionInput {
            instance: Some("dev".parse().unwrap()),
            ..SelectionInput::default()
        };
        assert!(select(&input).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_inferred_runtime_works_for_default_and_named_instances() {
        let mut input = SelectionInput::default();
        for instance in [None, Some("dev".parse().unwrap())] {
            input.instance = instance;
            let expected = berth_darwin_runtime::api_socket(None, input.instance.as_ref());
            assert_eq!(
                select(&input).unwrap(),
                Selection::Socket(expected.unwrap())
            );
        }
        input.runtime_dir = Some("relative".into());
        assert!(select(&input).is_err());
    }
}
