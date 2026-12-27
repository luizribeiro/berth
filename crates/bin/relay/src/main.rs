use std::{io, path::PathBuf, process::ExitCode};

use clap::Parser;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use sd_notify::NotifyState;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};

/// The library warns about every stranger, and strangers must not be able to fill the journal.
const QUIET: &str = "iroh_relay=error";

/// Forwards encrypted packets between the members of a fleet.
///
/// berthd starts it and writes its files. It holds no key and never asks berthd anything.
#[derive(Parser)]
#[command(name = "roost-relay", bin_name = "roost-relay", version)]
struct Args {
    /// Read again whenever it changes.
    #[arg(long)]
    config: PathBuf,
}

// The unit allows 64 threads, and by default there would be one for every core and more.
#[tokio::main(worker_threads = 4)]
async fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .parse_lossy(std::env::var("RUST_LOG").unwrap_or_else(|_| QUIET.into())),
        )
        .with_writer(io::stderr)
        .init();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("roost-relay: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Strangers can hold a connection open for half a minute before they have to say who they are. With
/// the usual limit of 1024 files, some of them would keep everybody else out.
fn allow_many_connections() {
    let maximum = getrlimit(Resource::Nofile).maximum;
    let limit = Rlimit {
        current: maximum,
        maximum,
    };
    if let Err(error) = setrlimit(Resource::Nofile, limit) {
        tracing::warn!(%error, "cannot raise the limit of open files");
    }
}

async fn run(args: Args) -> anyhow::Result<()> {
    allow_many_connections();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    let ready = |_: &_| {
        if let Err(error) = sd_notify::notify(&[NotifyState::Ready]) {
            tracing::warn!(%error, "cannot tell systemd that the relay is ready");
        }
    };
    berth_relay::run(&args.config, ready, shutdown).await
}
