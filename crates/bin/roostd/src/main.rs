use std::process::ExitCode;

use clap::{Parser, Subcommand};
use roost_host::user_session::{self, UserArgs};
use roost_storage::inspect::{self, InspectArgs};
use roostd::run::{self, RunArgs};

#[derive(Parser)]
#[command(
    name = "roostd",
    bin_name = "roostd",
    version,
    about,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground. The default.
    #[doc(alias = "roostd.run")]
    Run(RunArgs),
    /// Manage a daemon that runs as your own user.
    User(UserArgs),
    #[command(hide = true)]
    InspectImage(InspectArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command.unwrap_or(Command::Run(cli.run)) {
        Command::Run(args) => run::main(args).map(|()| ExitCode::SUCCESS),
        Command::User(args) => user_session::main(args).map(|()| ExitCode::SUCCESS),
        Command::InspectImage(args) => {
            // SAFETY: CLI dispatch precedes daemon startup, and parsing the arguments
            // leaves no live descriptor owners beyond stdio.
            #[allow(unsafe_code)]
            unsafe {
                inspect::main(args)
            }
        }
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("roostd: {error:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_commands() {
        use clap::CommandFactory as _;

        let cli = Cli::command();
        // Only macOS has `user up --backend`. A Linux regeneration must keep it.
        #[cfg(not(target_os = "macos"))]
        let cli = cli.mut_subcommand("user", |user| {
            use clap::Args as _;
            user.mut_subcommand("up", roost_host::BackendArgs::<true>::augment_args)
        });
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("commands.json");
        roost_forms::commands::check(file, &cli);
    }

    #[test]
    fn version_uses_the_public_name() {
        let version = Cli::try_parse_from(["roostd", "--version"])
            .err()
            .expect("--version should exit before running the daemon");
        assert_eq!(version.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            version.to_string(),
            concat!("roostd ", env!("CARGO_PKG_VERSION"), "\n")
        );
    }

    #[test]
    fn backend_order_survives_both_forms_of_the_flag() {
        use roost_host::Backend::{Qemu, Vz};
        let together = Cli::try_parse_from(["roostd", "--backend", "vz,qemu"]).unwrap();
        assert_eq!(together.run.backend.order, [Vz, Qemu]);
        let repeated =
            Cli::try_parse_from(["roostd", "--backend", "qemu", "--backend", "vz"]).unwrap();
        assert_eq!(repeated.run.backend.order, [Qemu, Vz]);
    }

    #[test]
    fn every_system_takes_a_start_as_before() {
        Cli::try_parse_from(["roostd", "user", "up", "--as-before"]).unwrap();
    }

    #[test]
    fn running_the_daemon_is_the_default_command() {
        let args = ["roostd", "--instance", "test", "--backend", "fake"];
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.run.backend.order, [roost_host::Backend::Fake]);

        let cli = Cli::try_parse_from(["roostd", "user", "status"]).unwrap();
        assert!(matches!(cli.command, Some(Command::User(_))));
    }
}
