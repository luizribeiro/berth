//! The Roost CLI. Only local service management needs `roostd` installed on this machine.

mod access;
mod app;
mod apply;
mod backup;
#[cfg(test)]
mod bindings;
mod context;
mod exit;
mod fleet;
mod grant;
mod history;
mod image;
mod keys;
mod local;
mod login;
mod node;
mod object;
mod offer;
mod output;
mod parse;
mod settings;
mod storage;
mod system;
mod terminal;
mod vm;
mod volume;

use std::{ffi::OsString, process::ExitCode, time::Duration};

use anyhow::Context as _;
use clap::{
    ArgMatches, CommandFactory, FromArgMatches as _, Parser, Subcommand,
    error::{ContextKind, ContextValue, ErrorKind},
    parser::ValueSource,
};
use clap_complete::Shell;
use roost_auth::NodeRef;
use roost_client::{CONTEXT_VAR, Destination, INSTANCE_VAR, Selector};
use roost_types::InstanceName;

pub use exit::EXIT_CODES;

use app::App;
use output::Format;

#[derive(Parser)]
#[command(
    name = "roost",
    bin_name = "roost",
    version,
    about,
    after_help = exit::summary()
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
    /// Whether an argument is `-`. Standard input is then no place to ask anything.
    #[arg(skip)]
    reads_input: bool,
}

#[derive(Clone, Debug, clap::Args)]
#[command(next_help_heading = "Global options")]
pub struct Global {
    /// Use this context: a fleet by its name, `local` for your own node on this machine, or
    /// `system` for the system service of this machine.
    #[arg(id = "context", long = "context", global = true, env = CONTEXT_VAR, hide_env_values = true, value_name = "NAME")]
    context_arg: Option<OsString>,
    #[arg(skip)]
    context: Option<Destination>,
    /// Use the daemon that you run yourself under this name.
    #[arg(id = "instance", long = "instance", global = true, env = INSTANCE_VAR, hide_env_values = true, value_name = "NAME")]
    instance_arg: Option<OsString>,
    #[arg(skip)]
    instance: Option<InstanceName>,
    /// Whether the context or the instance is from the command line, and not from a variable.
    #[arg(skip)]
    is_typed: bool,
    /// Ask this node of the fleet, instead of the first one that answers.
    #[arg(long, global = true, value_name = "NODE")]
    via: Option<NodeRef>,
    /// Reach the fleet through its relays only, never directly.
    #[arg(
        long,
        global = true,
        env = "ROOST_RELAY_ONLY",
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    relay_only: bool,
    /// How long to wait for something to finish, such as 90s or 10m. Without it 5 minutes, and
    /// `vm stop`, `vm restart` and `vm delete` add the time that the guest may take.
    #[arg(long, global = true, value_parser = parse::duration)]
    timeout: Option<Duration>,
    #[arg(long, short, global = true, value_enum, default_value_t)]
    output: Format,
}

#[derive(Subcommand)]
enum Command {
    /// Create, control and delete VMs.
    #[command(subcommand)]
    Vm(vm::Command),
    /// Manage the images that disks start from.
    #[command(subcommand)]
    Image(image::Command),
    /// Manage disks that outlive a VM.
    #[command(subcommand)]
    Volume(volume::Command),
    /// See what backups there are, and manage the keys that open them. `roost vm backup` makes one.
    #[command(subcommand)]
    Backup(backup::Command),
    /// Manage the storage pools of a node.
    #[command(subcommand)]
    Storage(storage::Command),
    /// Manage the nodes of the fleet.
    #[command(subcommand)]
    Node(node::Command),
    /// Set up the fleet, and add or remove its members.
    #[command(subcommand)]
    Fleet(fleet::Command),
    /// See what counts for the VMs of a project, and who says so. `roost fleet settings`,
    /// `roost node settings` and `roost access project set` change it.
    #[command(subcommand)]
    Settings(settings::Command),
    /// Say who may do what.
    #[command(subcommand)]
    Access(access::Command),
    /// Let a VM create VMs of its own.
    #[command(subcommand)]
    Grant(grant::Command),
    /// Give this device access to a fleet.
    Login(login::Login),
    /// Forget a fleet and delete this device's key for it.
    Logout(login::Logout),
    /// Choose where commands go: to a fleet, or to a node on this machine.
    #[command(subcommand)]
    Context(context::Command),
    /// Run a node of your own on this machine.
    #[command(subcommand)]
    Local(local::Command),
    /// Show who you are to the node that answers.
    Whoami,
    /// Show what was allowed and what was denied.
    Audit(history::Audit),
    /// Follow changes as they happen.
    Events(history::Events),
    /// Show operations, or wait for one.
    #[command(subcommand)]
    Op(history::Operations),
    /// Make the API match a file of declared objects.
    Apply(apply::Apply),
    /// Show the version of this program and of the node that answers.
    Version,
    /// Print a completion script for your shell.
    Completions { shell: Shell },
}

impl Cli {
    /// Clap resolves explicit flags even on subcommands. Defer decoding and validating selectors
    /// until their precedence is known, since an ignored environment value may be invalid.
    fn from_args(
        args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    ) -> Result<Self, clap::Error> {
        let mut command = command();
        let matches = command
            .try_get_matches_from_mut(args)
            .map_err(name_replacement)?;
        let mut cli = Self::from_arg_matches(&matches)?;
        let is_typed = |name| matches.value_source(name) == Some(ValueSource::CommandLine);
        let (context_typed, instance_typed) = (is_typed("context"), is_typed("instance"));
        cli.reads_input = reads_input(&matches);
        let global = &mut cli.global;
        global.is_typed = context_typed || instance_typed;
        if context_typed && instance_typed {
            let message = "--context and --instance name two places; give only one of them";
            return Err(command.error(ErrorKind::ArgumentConflict, message));
        }
        let selector = match (global.context_arg.take(), global.instance_arg.take()) {
            (Some(value), _) if context_typed => Selector::Context(value),
            (_, Some(value)) if instance_typed => Selector::Instance(value),
            (context, instance) => Selector::Environment { context, instance },
        };
        (global.context, global.instance) = selector
            .resolve()
            .map_err(|message| command.error(ErrorKind::ValueValidation, message))?;
        Ok(cli)
    }

    fn may_offer(&self) -> bool {
        // Some commands own the terminal or have their own rules for choosing a node.
        !self.reads_input
            && !matches!(
                &self.command,
                Command::Vm(
                    vm::Command::Console(_)
                        | vm::Command::Exec(_)
                        | vm::Command::Connect(_)
                        | vm::Command::Ssh(_)
                ) | Command::Fleet(fleet::Command::Join { .. })
                    | Command::Login(_)
                    | Command::Logout(_)
                    | Command::Context(_)
                    | Command::Local(_)
                    | Command::Version
                    | Command::Completions { .. }
            )
    }
}

/// Scripts, notes and the pages of others go on naming what an older version had.
fn name_replacement(mut error: clap::Error) -> clap::Error {
    let names = |kind, former: &str| match error.get(kind) {
        Some(ContextValue::String(name)) => name == former,
        _ => false,
    };
    let tip = if names(ContextKind::InvalidSubcommand, "sandbox") {
        "`roost vm create --image IMAGE --delete-after 1h` makes a VM that is deleted after that time"
    } else if names(ContextKind::InvalidArg, "--keep")
        && names(ContextKind::SuggestedArg, "--keep-stopped")
    {
        // Both name the similar option, which deletes the VM of somebody who wants to keep it.
        for kind in [ContextKind::SuggestedArg, ContextKind::Usage] {
            error.remove(kind);
        }
        "`--persistent` keeps the VM"
    } else {
        return error;
    };
    error.insert(
        ContextKind::Suggested,
        ContextValue::StyledStrs(vec![tip.into()]),
    );
    error
}

fn reads_input(matches: &ArgMatches) -> bool {
    let mut values = (matches.ids())
        .filter_map(|id| matches.try_get_raw(id.as_str()).ok().flatten())
        .flatten();
    let below = matches.subcommand();
    values.any(|value| value == "-") || below.is_some_and(|(_, matches)| reads_input(matches))
}

pub fn command() -> clap::Command {
    Cli::command()
}

pub fn main() -> ExitCode {
    let cli = Cli::from_args(std::env::args_os()).unwrap_or_else(|error| error.exit());
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting")
    {
        Ok(runtime) => runtime,
        Err(error) => return exit::report(&error),
    };
    let result = runtime.block_on(run(cli));
    // A read from the terminal cannot be interrupted, and would keep the program alive.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => exit::report(&error),
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let may_offer = cli.may_offer();
    let app = App::new(cli.global, may_offer)?;
    let result = match cli.command {
        Command::Vm(command) => vm::run(&app, command).await,
        Command::Image(command) => image::run(&app, command).await,
        Command::Volume(command) => volume::run(&app, command).await,
        Command::Backup(command) => backup::run(&app, command).await,
        Command::Storage(command) => storage::run(&app, command).await,
        Command::Node(command) => node::run(&app, command).await,
        Command::Fleet(command) => fleet::run(&app, command).await,
        Command::Settings(command) => settings::run(&app, command).await,
        Command::Access(command) => access::run(&app, command).await,
        Command::Grant(command) => grant::run(&app, command).await,
        Command::Login(options) => login::login(&app, options).await,
        Command::Logout(options) => login::logout(&app, options).await,
        Command::Context(command) => context::run(&app, command).await,
        Command::Local(command) => local::run(&app, command).await,
        Command::Whoami => access::whoami(&app).await,
        Command::Audit(options) => history::audit(&app, options).await,
        Command::Events(options) => history::events(&app, options).await,
        Command::Op(command) => history::operations(&app, command).await,
        Command::Apply(options) => apply::run(&app, options).await,
        Command::Version => app::version(&app).await,
        Command::Completions { shell } => {
            let mut script = Vec::new();
            let mut command = Cli::command();
            clap_complete::generate(shell, &mut command, "roost", &mut script);
            output::raw(&script)
        }
    };
    app.finish().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings() -> Vec<bindings::Binding> {
        use bindings::{bind, local};
        use roost_api::ops;
        let rows =
            vec![
            bind("login", &ops::INVITE_ACCEPT).and(&ops::ROSTER_GET).note(
                "with `--at` it only reads the roster, because the fleet knows the key already",
            ),
            bind("logout", &ops::KEY_REVOKE).note(
                "asks the fleet only with `--revoke`, and otherwise changes this device alone",
            ),
            bind("whoami", &ops::WHOAMI_GET),
            bind("audit", &ops::AUDIT_LIST),
            bind("events", &ops::EVENT_WATCH),
            bind("version", &ops::VERSION_GET),
            local("completions", "prints a program that is part of this one"),
        ];
        [
            rows,
            vm::bindings(),
            image::bindings(),
            volume::bindings(),
            backup::bindings(),
            storage::bindings(),
            node::bindings(),
            fleet::bindings(),
            access::bindings(),
            grant::bindings(),
            context::bindings(),
            local::bindings(),
            history::bindings(),
            apply::bindings(),
        ]
        .concat()
    }

    #[test]
    fn catalogue_commands() -> anyhow::Result<()> {
        let expected = bindings::inventory(&local::every_option(Cli::command()), &bindings());
        let expected = expected.map_err(anyhow::Error::msg)?;
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("commands.json");
        roost_forms::check_generated(file, &expected);
        Ok(())
    }

    #[test]
    fn the_arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn whoever_types_a_former_command_hears_what_does_the_same() {
        let said = |line: &str| {
            let args = ["roost"].into_iter().chain(line.split(' '));
            let error = Cli::from_args(args).err().unwrap();
            assert_eq!(error.exit_code(), 2, "{line}");
            error.to_string()
        };
        let now = "`roost vm create --image IMAGE --delete-after 1h`";
        assert!(said("sandbox run debian-13 --cpus 2").contains(now));
        assert!(!said("sandboxes").contains(now));
        for line in ["vm set web --keep", "vm set web --keep --protected off"] {
            let said = said(line);
            assert!(said.contains("tip: `--persistent` keeps the VM"), "{said}");
            assert!(!said.contains("--keep-stopped"), "{said}");
        }
        assert!(!said("vm delete web --keep").contains("--persistent"));
    }

    #[test]
    fn a_dash_anywhere_is_standard_input() {
        let reads_input = |line: &str| {
            let args = ["roost"].into_iter().chain(line.split(' '));
            Cli::from_args(args).unwrap().reads_input
        };
        for line in [
            "apply --file -",
            "vm set web --file=-",
            "vm set web -f-",
            "vm create web --image debian-13 --user-data -",
            "login -",
        ] {
            assert!(reads_input(line), "{line}");
        }
        for line in ["vm list", "vm set web --file web-", "-o json vm show web"] {
            assert!(!reads_input(line), "{line}");
        }
    }
}
