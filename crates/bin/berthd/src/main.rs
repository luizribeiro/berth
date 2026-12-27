use std::process::ExitCode;

use berth_host::user_session::{self, UserArgs};
use berth_storage::inspect::{self, InspectArgs};
use berthd::run::{self, RunArgs};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "berthd",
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
    Run(RunArgs),
    /// Manage a daemon that runs as your own user.
    User(UserArgs),
    #[command(hide = true)]
    InspectImage(InspectArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command.unwrap_or(Command::Run(cli.run)) {
        Command::Run(args) => run::main(args),
        Command::User(args) => user_session::main(args),
        Command::InspectImage(args) => inspect::main(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("berthd: {error:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_the_daemon_is_the_default_command() {
        let args = ["berthd", "--instance", "test", "--backend", "fake"];
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.run.backend, run::BackendArg::Fake);

        let cli = Cli::try_parse_from(["berthd", "user", "status"]).unwrap();
        assert!(matches!(cli.command, Some(Command::User(_))));
    }
}
