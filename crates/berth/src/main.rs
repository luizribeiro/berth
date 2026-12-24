//! The command line of berth. It only talks to the API, so it needs nothing of a node.

mod output;
mod vm;

use std::{path::PathBuf, process::ExitCode, time::Duration};

use anyhow::Context;
use berth_api::ProblemCode;
use berth_client::{Client, ClientError, ConnectOptions, ContextStore, SelectionInput, select};
use berth_types::{InstanceName, Name};
use clap::{Parser, Subcommand};

use output::Format;

#[derive(Parser)]
#[command(name = "berth", version, about)]
struct Cli {
    /// Use the fleet of this saved context.
    #[arg(long, global = true, env = "BERTH_CONTEXT")]
    context: Option<Name>,
    /// Use the daemon that you run yourself under this name.
    #[arg(long, global = true, env = "BERTH_INSTANCE")]
    instance: Option<InstanceName>,
    #[arg(long, short, global = true, value_enum, default_value_t)]
    output: Format,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create, control and delete VMs.
    #[command(subcommand)]
    Vm(vm::Command),
}

/// Scripts can rely on these. clap exits with 2 when it does not understand the arguments.
const FAILED: u8 = 1;
const DENIED: u8 = 3;
const NOT_FOUND: u8 = 4;
const UNKNOWN_OUTCOME: u8 = 5;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting")
        .and_then(|runtime| runtime.block_on(run(cli)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("berth: {error:#}");
            let problem = error.downcast_ref().and_then(ClientError::problem);
            if let Some(hint) = problem.and_then(|problem| problem.hint.as_ref()) {
                eprintln!("hint: {hint}");
            }
            exit_code(&error).into()
        }
    }
}

fn exit_code(error: &anyhow::Error) -> u8 {
    let Some(error) = error.downcast_ref::<ClientError>() else {
        return FAILED;
    };
    if matches!(error, ClientError::Timeout | ClientError::UnknownOutcome) {
        return UNKNOWN_OUTCOME;
    }
    match error.problem().map(|problem| problem.code) {
        Some(ProblemCode::Unauthenticated | ProblemCode::Forbidden) => DENIED,
        Some(ProblemCode::NotFound) => NOT_FOUND,
        Some(ProblemCode::OutcomeUnknown | ProblemCode::Timeout) => UNKNOWN_OUTCOME,
        _ => FAILED,
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let contexts = ContextStore::new(config_dir()?);
    let selection = select(&SelectionInput::detect(
        cli.context,
        cli.instance,
        &contexts,
    )?)?;
    let client = Client::connect(&selection, &contexts, ConnectOptions::default()).await?;
    let result = match cli.command {
        Command::Vm(command) => vm::run(&client, command, cli.output).await,
    };
    client.close().await;
    result
}

fn config_dir() -> anyhow::Result<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let config = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))
        .context("neither XDG_CONFIG_HOME nor HOME is set")?;
    Ok(config.join("berth"))
}

/// How long to wait for something that has no limit of its own.
const PATIENCE: Duration = Duration::from_secs(300);

#[cfg(test)]
mod tests {
    use berth_api::Problem;
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn exit_codes_tell_what_kind_of_failure_it_was() {
        let code = |code| {
            let error = ClientError::from(Problem::new(code, "no"));
            exit_code(&anyhow::Error::from(error))
        };
        assert_eq!(code(ProblemCode::Forbidden), DENIED);
        assert_eq!(code(ProblemCode::NotFound), NOT_FOUND);
        assert_eq!(code(ProblemCode::NotImplemented), FAILED);
        assert_eq!(exit_code(&ClientError::Timeout.into()), UNKNOWN_OUTCOME);
        assert_eq!(exit_code(&anyhow::anyhow!("no")), FAILED);
    }
}
