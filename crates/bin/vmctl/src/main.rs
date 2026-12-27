//! What systemd runs around a VMM. None of it needs roostd, so a VM starts, stops and comes back
//! after a reboot while roostd is down.

mod account;
mod bringup;
mod cleanup;
mod render;
mod stop;
mod vmm;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use roost_hostfx::{Executor, Paths, ProcessEnv, limit_stops};
use roost_types::VmId;

#[derive(Parser)]
#[command(name = "roost-vmctl", bin_name = "roost-vmctl", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make the guest of a started VMM run (ExecStartPost).
    Bringup { vm: VmId },
    /// Ask the guest to shut down, and insist after a while (ExecStop).
    Stop { vm: VmId },
    /// Record how the VMM ended (ExecStopPost).
    Cleanup { vm: VmId },
    /// Start the VMs that start with the host, one after the other.
    Autostart,
    /// Leave no VM more time to stop than the host allows when it goes down.
    LimitStops,
    /// Write the unit files, for whoever builds a package.
    RenderUnits(render::Args),
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("roost-vmctl: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> anyhow::Result<()> {
    let paths = || Paths::from_env(&ProcessEnv);
    match command {
        Command::Bringup { vm } => bringup::run(&paths()?, vm),
        Command::Stop { vm } => stop::run(&paths()?, vm),
        Command::Cleanup { vm } => cleanup::run(&paths()?, vm),
        Command::Autostart => autostart(paths()?),
        Command::LimitStops => {
            let report = |error| eprintln!("<4>a VM may take longer to stop: {error}");
            Ok(limit_stops(&paths()?, report)?)
        }
        Command::RenderUnits(args) => render::run(&args),
    }
}

fn autostart(paths: Paths) -> anyhow::Result<()> {
    // A VM that fails has a failed unit of its own to show for it.
    Executor::from_env(paths, &ProcessEnv)?.autostart(|vm, started| match started {
        Ok(()) => eprintln!("VM {vm} is up"),
        Err(refusal) => eprintln!("<4>VM {vm} did not start: {refusal}"),
    })?;
    Ok(())
}
