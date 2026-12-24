//! Runs one catalogue of cases against a backend.

mod bench;
mod cases;
mod fake;
mod guest;

use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use libtest_mimic::{Arguments, Trial};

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
    let cases = match cli.backend {
        Backend::Fake => cases::catalogue::<fake::FakeBench>(),
        Backend::Qemu | Backend::Ch => {
            eprintln!("berth-conformance: {:?} is not implemented", cli.backend);
            return ExitCode::from(2);
        }
    };
    let trials = cases.into_iter().map(|(name, case)| {
        Trial::test(name, move || {
            case().map_err(|error| format!("{error:#}").into())
        })
    });
    let arguments = Arguments {
        filter: cli.filter,
        ..Arguments::default()
    };
    libtest_mimic::run(&arguments, trials.collect()).exit_code()
}
