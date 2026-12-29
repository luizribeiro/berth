use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
};

use roost_types::{InstanceName, Name, ParseError};
use serde::Serialize;

use crate::{ClientError, ContextStore, Destination};

/// Exists only inside a guest. Its directory is not the one of [`SYSTEM_SOCKET`], where the daemon
/// of a roost that runs inside the guest may write.
pub const GUEST_SOCKET: &str = "/run/roost-guest/api.sock";
/// The daemon that runs as a system service.
pub const SYSTEM_SOCKET: &str = "/run/roost/api.sock";
pub const CONTEXT_VAR: &str = "ROOST_CONTEXT";
pub const INSTANCE_VAR: &str = "ROOST_INSTANCE";
/// The instance that [`Destination::Local`] stands for.
pub const DEFAULT_INSTANCE: &str = "default";

/// An ignored environment value may be invalid, even as UTF-8.
pub enum Selector {
    Context(OsString),
    Instance(OsString),
    Environment {
        context: Option<OsString>,
        instance: Option<OsString>,
    },
}

impl Selector {
    pub fn resolve(self) -> Result<(Option<Destination>, Option<InstanceName>), String> {
        fn parse<T: TryFrom<String, Error = ParseError>>(
            value: OsString,
            source: &str,
        ) -> Result<T, String> {
            let value = value
                .into_string()
                .map_err(|_| format!("{source} is not UTF-8"))?;
            T::try_from(value).map_err(|error| format!("{source}: {error}"))
        }
        match self {
            Self::Context(value) => Ok((Some(parse(value, "--context")?), None)),
            Self::Instance(value) => Ok((None, Some(parse(value, "--instance")?))),
            Self::Environment {
                context: Some(value),
                ..
            } if !value.is_empty() => Ok((Some(parse(value, CONTEXT_VAR)?), None)),
            Self::Environment {
                instance: Some(value),
                ..
            } if !value.is_empty() => Ok((None, Some(parse(value, INSTANCE_VAR)?))),
            Self::Environment { .. } => Ok((None, None)),
        }
    }
}

/// Everything the choice depends on, so it can be tested without an environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionInput {
    /// `--context` or `ROOST_CONTEXT`.
    pub context: Option<Destination>,
    /// `--instance` or `ROOST_INSTANCE`.
    pub instance: Option<InstanceName>,
    /// Whether the context or instance is from the command itself. A guest's variable must not lead
    /// away from the host's API, but somebody who names an instance means it.
    pub is_typed: bool,
    /// The saved selection.
    pub current_context: Option<Destination>,
    pub guest_socket_exists: bool,
    /// The user's runtime directory.
    pub runtime_dir: Option<PathBuf>,
}

impl SelectionInput {
    /// Adds what the environment says to what the user asked for.
    pub fn detect(
        context: Option<Destination>,
        instance: Option<InstanceName>,
        contexts: &ContextStore,
    ) -> Result<Self, ClientError> {
        // Whoever names a place gets there, whatever is wrong with the saved selection.
        let current_context = if context.is_none() && instance.is_none() {
            contexts.current()?
        } else {
            None
        };
        Ok(Self {
            context: context.map(|asked| contexts.resolve(asked)).transpose()?,
            instance,
            is_typed: false,
            current_context,
            guest_socket_exists: Path::new(GUEST_SOCKET).exists(),
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        })
    }
}

/// Where requests go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// A saved fleet.
    Context(Name),
    Guest,
    /// An instance of the user on this machine.
    Instance {
        name: InstanceName,
        socket: PathBuf,
    },
    /// The system service of this machine.
    System,
}

impl Selection {
    /// A short name to show.
    pub fn label(&self) -> String {
        match self {
            Self::Context(name) => name.to_string(),
            Self::Guest => "guest".into(),
            Self::Instance { .. } if self.is_local() => "local".into(),
            Self::Instance { name, .. } => name.to_string(),
            Self::System => "system".into(),
        }
    }

    /// Whether this is what [`Destination::Local`] stands for. The label does not tell, because a
    /// fleet or another instance can be called `local`.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Instance { name, .. } if name.as_str() == DEFAULT_INSTANCE)
    }
}

/// Why a [`Selection`] was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChosenBy {
    ContextFlag,
    ContextVariable,
    InstanceFlag,
    InstanceVariable,
    Guest,
    Saved,
    Default,
}

impl fmt::Display for ChosenBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::ContextFlag => "--context",
            Self::ContextVariable => CONTEXT_VAR,
            Self::InstanceFlag => "--instance",
            Self::InstanceVariable => INSTANCE_VAR,
            Self::Guest => "guest",
            Self::Saved => "saved",
            Self::Default => "default",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub selection: Selection,
    pub by: ChosenBy,
}

/// The first that applies: a named context, an instance named in the command, the guest socket, the
/// instance of the variable, the saved selection, the platform's default local socket.
pub fn select(input: &SelectionInput) -> Result<Choice, ClientError> {
    let chosen = |selection, by| Ok(Choice { selection, by });
    if let Some(context) = &input.context {
        let by = if input.is_typed {
            ChosenBy::ContextFlag
        } else {
            ChosenBy::ContextVariable
        };
        return chosen(destination(context, input)?, by);
    }
    let is_instance_typed = input.instance.is_some() && input.is_typed;
    if input.guest_socket_exists && !is_instance_typed {
        return chosen(Selection::Guest, ChosenBy::Guest);
    }
    if let Some(name) = &input.instance {
        let by = if input.is_typed {
            ChosenBy::InstanceFlag
        } else {
            ChosenBy::InstanceVariable
        };
        return chosen(instance(name.clone(), input)?, by);
    }
    if let Some(saved) = &input.current_context {
        return chosen(destination(saved, input)?, ChosenBy::Saved);
    }
    let selection = if cfg!(target_os = "macos") {
        destination(&Destination::Local, input)?
    } else {
        Selection::System
    };
    chosen(selection, ChosenBy::Default)
}

fn destination(of: &Destination, input: &SelectionInput) -> Result<Selection, ClientError> {
    match of {
        Destination::Fleet(name) => Ok(Selection::Context(name.clone())),
        Destination::Local => {
            let name = (DEFAULT_INSTANCE.parse())
                .map_err(|error: ParseError| ClientError::Context(error.to_string()))?;
            instance(name, input)
        }
        Destination::System => check_system().map(|()| Selection::System),
    }
}

fn instance(name: InstanceName, input: &SelectionInput) -> Result<Selection, ClientError> {
    #[cfg(target_os = "macos")]
    let socket = roost_darwin_runtime::api_socket(input.runtime_dir.as_deref(), Some(&name))
        .map_err(|error| roost_transport::DialError::Config(error.to_string()))?;
    #[cfg(not(target_os = "macos"))]
    let socket = {
        let runtime_dir = input.runtime_dir.as_ref().ok_or_else(|| {
            ClientError::Context(format!(
                "XDG_RUNTIME_DIR is not set, so the socket of instance {name} is unknown"
            ))
        })?;
        let runtime = runtime_dir.join("roost").join(name.as_str());
        runtime.join("api.sock")
    };
    Ok(Selection::Instance { name, socket })
}

/// Whether this platform can run the daemon as a system service.
pub(crate) fn system_is_supported() -> bool {
    cfg!(not(target_os = "macos"))
}

pub(crate) fn check_system() -> Result<(), ClientError> {
    if system_is_supported() {
        Ok(())
    } else {
        Err(ClientError::Context(
            "there is no system service on macOS; @local is the node of this user".into(),
        ))
    }
}

/// Whether the system service is set up here, whether or not it runs. `/etc/roost` can hold the files
/// of a guest agent or a relay, and `/var/lib/roost` stays after the service is removed.
pub fn has_system_service() -> bool {
    system_is_supported()
        && ["/run/roost", "/etc/roost/node.toml"]
            .iter()
            .any(|path| Path::new(path).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(name: &str) -> Destination {
        Destination::Fleet(name.parse().unwrap())
    }

    fn of_instance(name: &str, socket: &str) -> Selection {
        Selection::Instance {
            name: name.parse().unwrap(),
            socket: socket.into(),
        }
    }

    #[test]
    fn only_the_winning_name_is_validated_and_only_variables_may_be_empty() {
        let env = |context: &str, instance: &str| {
            Selector::Environment {
                context: Some(context.into()),
                instance: Some(instance.into()),
            }
            .resolve()
        };
        assert_eq!(
            env("home", "invalid!").unwrap(),
            (Some(fleet("home")), None)
        );
        assert_eq!(
            env("@local", "dev").unwrap(),
            (Some(Destination::Local), None)
        );
        assert_eq!(
            env("", "dev").unwrap(),
            (None, Some("dev".parse().unwrap()))
        );
        assert_eq!(env("", "").unwrap(), (None, None));
        assert!(env("invalid!", "dev").unwrap_err().starts_with(CONTEXT_VAR));
        assert!(
            Selector::Instance(OsString::new())
                .resolve()
                .unwrap_err()
                .starts_with("--instance")
        );
    }

    #[test]
    fn each_choice_yields_to_the_ones_before_it() {
        let mut input = SelectionInput {
            context: Some(fleet("named")),
            instance: Some("dev".parse().unwrap()),
            is_typed: true,
            current_context: Some(fleet("current")),
            guest_socket_exists: true,
            runtime_dir: Some("/run/user/1000".into()),
        };
        let choice = |input: &SelectionInput| {
            let choice = select(input).unwrap();
            (choice.selection, choice.by)
        };
        let context = |name: &str| Selection::Context(name.parse().unwrap());
        assert_eq!(choice(&input), (context("named"), ChosenBy::ContextFlag));
        input.is_typed = false;
        assert_eq!(
            choice(&input),
            (context("named"), ChosenBy::ContextVariable)
        );
        input.context = None;
        input.is_typed = true;
        let dev = of_instance("dev", "/run/user/1000/roost/dev/api.sock");
        assert_eq!(choice(&input), (dev.clone(), ChosenBy::InstanceFlag));
        input.is_typed = false;
        assert_eq!(choice(&input), (Selection::Guest, ChosenBy::Guest));
        input.guest_socket_exists = false;
        assert_eq!(choice(&input), (dev, ChosenBy::InstanceVariable));
        input.instance = None;
        assert_eq!(choice(&input), (context("current"), ChosenBy::Saved));
        input.current_context = None;
        #[cfg(target_os = "macos")]
        let expected = of_instance("default", "/run/user/1000/roost/default/api.sock");
        #[cfg(not(target_os = "macos"))]
        let expected = Selection::System;
        assert_eq!(choice(&input), (expected, ChosenBy::Default));
    }

    #[test]
    fn local_is_the_default_instance() {
        let by_instance = SelectionInput {
            instance: Some("default".parse().unwrap()),
            runtime_dir: Some("/run/user/1000".into()),
            ..SelectionInput::default()
        };
        let by_context = SelectionInput {
            context: Some(Destination::Local),
            instance: None,
            ..by_instance.clone()
        };
        let saved = SelectionInput {
            current_context: Some(Destination::Local),
            instance: None,
            ..by_instance.clone()
        };
        let local = of_instance("default", "/run/user/1000/roost/default/api.sock");
        for input in [by_instance, by_context, saved] {
            let selection = select(&input).unwrap().selection;
            assert_eq!(selection, local);
            assert_eq!(selection.label(), "local");
        }
    }

    #[test]
    fn the_system_service_exists_only_on_linux() {
        let input = SelectionInput {
            context: Some(Destination::System),
            ..SelectionInput::default()
        };
        if cfg!(target_os = "macos") {
            let error = select(&input).unwrap_err().to_string();
            assert!(error.contains("macOS"), "{error}");
        } else {
            assert_eq!(select(&input).unwrap().selection, Selection::System);
        }
    }

    #[test]
    fn a_fleet_called_like_this_machine_stays_itself() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["local", "system"] {
            let input = SelectionInput {
                current_context: Some(fleet(name)),
                ..SelectionInput::default()
            };
            let selection = Selection::Context(name.parse().unwrap());
            assert_eq!(select(&input).unwrap().selection, selection);
        }
        std::fs::write(dir.path().join("current-context"), "local\n").unwrap();
        let store = ContextStore::new(dir.path());
        let input = SelectionInput::detect(None, None, &store).unwrap();
        assert_eq!(input.current_context, Some(fleet("local")));
    }

    #[test]
    fn a_damaged_saved_selection_does_not_matter_to_whoever_names_a_place() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("current-context"), "not a name\n").unwrap();
        let store = ContextStore::new(dir.path());
        let dev = Some("dev".parse().unwrap());
        assert!(SelectionInput::detect(None, None, &store).is_err());
        assert!(SelectionInput::detect(None, dev, &store).is_ok());
        assert!(SelectionInput::detect(Some(Destination::Local), None, &store).is_ok());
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
            let expected = roost_darwin_runtime::api_socket(None, input.instance.as_ref()).unwrap();
            let selected = select(&input).unwrap().selection;
            assert!(
                matches!(&selected, Selection::Instance { socket, .. } if *socket == expected),
                "{selected:?}"
            );
        }
        input.runtime_dir = Some("relative".into());
        assert!(select(&input).is_err());
    }
}
