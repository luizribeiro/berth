use std::process::ExitCode;

use clap::{Parser, ValueEnum};

#[derive(Debug, Parser)]
struct Cli {
    backend: Backend,
    /// Run only cases whose name contains this.
    filter: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Backend {
    Fake,
    Qemu,
    Ch,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    eprintln!(
        "berth-conformance: no cases for {:?} (filter: {:?}) yet: not implemented",
        cli.backend, cli.filter
    );
    ExitCode::from(2)
}
