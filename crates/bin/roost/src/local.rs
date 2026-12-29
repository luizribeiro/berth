//! Delegate user service management to `roostd` so the CLI can ship on its own.

use std::{
    ffi::OsStr,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{self, Stdio},
};

use anyhow::Context as _;
use roost_client::{
    ChosenBy, Client, DEFAULT_INSTANCE, Destination, INSTANCE_VAR, SelectionInput, Selector, select,
};
use roost_types::InstanceName;
use serde_json::json;

use crate::{
    app::App,
    context::typed,
    exit::{self, usage},
    output,
};

const NO_ROOSTD: &str = "couldn't find `roostd` on PATH. Install `roost-node` to run VMs here \
     (`nix shell .` from a checkout), or use `roost login` to connect to a fleet.";

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Start the node on this machine, which runs as your own user.
    Start {
        #[cfg(target_os = "macos")]
        #[command(flatten)]
        backend: BackendOption,
    },
    /// Stop the node on this machine. Its VMs keep running unless asked otherwise.
    Stop {
        /// Stop its VMs as well.
        #[arg(long)]
        stop_vms: bool,
        #[cfg(not(target_os = "macos"))]
        #[command(flatten)]
        purge: PurgeOption,
    },
    /// Show whether the node on this machine runs.
    Status,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, clap::Args)]
pub struct BackendOption {
    /// Repeat or use a comma-separated list. Earlier backends win a tie.
    #[arg(long, value_name = "BACKEND", value_delimiter = ',')]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    backend: Vec<String>,
}

#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, clap::Args)]
pub struct PurgeOption {
    /// Remove everything that belongs to this instance, also its disks. Those in storage pools
    /// that have a path of their own stay there.
    #[arg(long)]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    purge: bool,
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::local;
    vec![
        local("local.start", "has roostd start the node of this machine"),
        local("local.stop", "has roostd stop the node of this machine"),
        local("local.status", "asks roostd about the node of this machine"),
    ]
}

/// The catalogue is the same on every system, so it needs the options that only others have.
#[cfg(test)]
pub fn every_option(cli: clap::Command) -> clap::Command {
    use clap::Args as _;
    cli.mut_subcommand("local", |local| {
        #[cfg(not(target_os = "macos"))]
        let local = local.mut_subcommand("start", BackendOption::augment_args);
        #[cfg(target_os = "macos")]
        let local = local.mut_subcommand("stop", PurgeOption::augment_args);
        local
    })
}

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    let instance = instance(app)?;
    let name = instance.as_str();
    let node = if name == DEFAULT_INSTANCE {
        "The local node".to_owned()
    } else {
        format!("The local node {name}")
    };
    match command {
        Command::Start {
            #[cfg(target_os = "macos")]
            backend,
        } => {
            #[cfg(target_os = "macos")]
            let backend = backend.backend;
            #[cfg(not(target_os = "macos"))]
            let backend = Vec::new();
            start(&instance, &backend, false)?;
            // The node runs, whatever is wrong with what is selected.
            let next = after_start(app, &instance).unwrap_or_else(|error| {
                output::warn(exit::said(&error));
                None
            });
            if !app.is_json() {
                output::line(format!("{node} is running."))?;
                if cfg!(target_os = "linux") {
                    output::line(
                        "VMs normally stop when you log out of your last session. \
                         Run `loginctl enable-linger` to keep them running.",
                    )?;
                }
                if let Some(next) = next {
                    output::line(next)?;
                }
            }
        }
        Command::Stop {
            stop_vms,
            #[cfg(not(target_os = "macos"))]
            purge,
        } => {
            #[cfg(not(target_os = "macos"))]
            let purge = purge.purge;
            #[cfg(target_os = "macos")]
            let purge = false;
            let mut roostd = roostd_user("down", &instance)?;
            if stop_vms {
                roostd.arg("--stop-vms");
            }
            if purge {
                roostd.arg("--purge");
            }
            finish(&mut roostd)?;
            if !app.is_json() {
                output::line(match (purge, stop_vms) {
                    (true, _) => format!("{node} and its disks are removed."),
                    (false, true) => format!("{node} and its VMs are stopped."),
                    (false, false) => {
                        format!("{node} is stopped. Any running VMs are still running.")
                    }
                })?;
            }
        }
        Command::Status => {
            let mut roostd = roostd_user("status", &instance)?;
            if app.is_json() {
                finish(&mut roostd)?;
            } else {
                check(roostd.status())?;
            }
        }
    }
    if app.is_json() {
        let running = is_running(app, &instance).await?;
        output::json(&json!({ "instance": name, "running": running }))?;
    }
    Ok(())
}

/// The instance that the command is about. A context says where other commands go, so only one that
/// was typed is a mistake.
fn instance(app: &App) -> anyhow::Result<InstanceName> {
    let global = &app.global;
    let has_context = global.context.is_some();
    if has_context && global.is_typed {
        return Err(usage(
            "`roost local` manages this machine; leave out --context",
        ));
    }
    if global.via.is_some() {
        return Err(usage("`roost local` manages this machine; leave out --via"));
    }
    let mut instance = global.instance.clone();
    // A context from its variable hides the instance of the other variable from everything else.
    if has_context {
        let variable = Selector::Environment {
            context: None,
            instance: std::env::var_os(INSTANCE_VAR),
        };
        (_, instance) = variable.resolve().map_err(usage)?;
    }
    match instance {
        Some(instance) => Ok(instance),
        None => (DEFAULT_INSTANCE.parse()).context("naming the default instance"),
    }
}

/// The first roostd that PATH leads to.
pub fn roostd() -> Option<PathBuf> {
    find_roostd(&std::env::var_os("PATH")?)
}

fn find_roostd(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        // A relative entry would run whatever the current directory happens to hold.
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("roostd"))
        .find(|file| {
            file.metadata()
                .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
        })
}

/// Has roostd start the node. `as_before` makes it refuse to change how it was last set up.
pub fn start(instance: &InstanceName, backend: &[String], as_before: bool) -> anyhow::Result<()> {
    let mut roostd = roostd_user("up", instance)?;
    for backend in backend {
        roostd.args(["--backend", backend]);
    }
    if as_before {
        roostd.arg("--as-before");
    }
    finish(&mut roostd)
}

fn roostd_user(verb: &str, instance: &InstanceName) -> anyhow::Result<process::Command> {
    let program = roostd().context(NO_ROOSTD)?;
    let mut command = process::Command::new(program);
    command.args(["user", verb, "--instance", instance.as_str()]);
    Ok(command)
}

/// Keeps what roostd prints to itself, because it names commands of its own.
fn finish(roostd: &mut process::Command) -> anyhow::Result<()> {
    let output = roostd.stderr(Stdio::inherit()).output();
    check(output.map(|output| output.status))
}

/// roostd has said on standard error why it failed.
fn check(status: std::io::Result<process::ExitStatus>) -> anyhow::Result<()> {
    if status.context("running roostd")?.success() {
        Ok(())
    } else {
        Err(exit::failed())
    }
}

/// Uses the new node from now on if this device has nowhere else to go, or tells how to.
fn after_start(app: &App, instance: &InstanceName) -> anyhow::Result<Option<String>> {
    if instance.as_str() != DEFAULT_INSTANCE {
        let how = format!("`roost --instance {instance} vm list` lists its VMs.");
        return Ok(Some(how));
    }
    let is_first = app.is_first_destination()?;
    if is_first {
        app.contexts.set_current(&Destination::Local)?;
    }
    let local = typed(app, &Destination::Local);
    let Some(choice) = app.choice_in_use()? else {
        let how = format!("Select this node with `roost context use {local}`.");
        return Ok(Some(how));
    };
    if choice.selection.is_local() {
        return Ok(is_first.then(|| "Commands now use it.".to_owned()));
    }
    let how = match choice.by {
        ChosenBy::Saved | ChosenBy::Default => format!("Switch with `roost context use {local}`"),
        _ => format!("Use `--context {local}` for this node"),
    };
    let (place, by) = (choice.selection.label(), choice.by);
    Ok(Some(format!("Commands still go to {place} ({by}). {how}.")))
}

async fn is_running(app: &App, instance: &InstanceName) -> anyhow::Result<bool> {
    let input = SelectionInput {
        is_typed: true,
        ..SelectionInput::detect(None, Some(instance.clone()), &app.contexts)?
    };
    match Client::connect(&select(&input)?.selection, &app.contexts, app.options()).await {
        Ok(_) => Ok(true),
        Err(error) if error.nobody_listens() => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn only_an_executable_file_on_an_absolute_path_is_roostd() {
        let root = tempfile::tempdir().unwrap();
        let [directory, plain, program] =
            ["directory", "plain", "program"].map(|name| root.path().join(name));
        fs::create_dir_all(directory.join("roostd")).unwrap();
        for (holder, mode) in [(&plain, 0o644), (&program, 0o755)] {
            fs::create_dir(holder).unwrap();
            fs::write(holder.join("roostd"), "").unwrap();
            fs::set_permissions(holder.join("roostd"), fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([&directory, &plain, &program]).unwrap();
        assert_eq!(find_roostd(&path), Some(program.join("roostd")));
        let path = std::env::join_paths([&directory, &plain]).unwrap();
        assert_eq!(find_roostd(&path), None);
        assert_eq!(find_roostd(OsStr::new(".:")), None);
    }
}
