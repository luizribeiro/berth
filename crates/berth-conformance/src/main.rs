//! Runs one catalogue of cases against a backend. `BERTH_BUNDLE` names the runtime's manifest, and
//! `BERTH_BIN_DIR` the directory with `berth-launch`.

mod bench;
mod cases;
mod fake;
mod guest;
mod namespace;
mod net;
mod qemu;

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, ValueEnum};
use libtest_mimic::{Arguments, Trial};

#[derive(Debug, Parser)]
struct Cli {
    backend: Backend,
    /// Run only cases whose name contains this.
    filter: Option<String>,
    /// Write what was said to QEMU to `<case>.jsonl` in this directory.
    #[arg(long)]
    record: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Backend {
    Fake,
    Qemu,
    Ch,
}

fn main() -> ExitCode {
    if let Some(ended) = net::serve() {
        return ended;
    }
    let cli = Cli::parse();
    let (cases, at_once) = match cli.backend {
        Backend::Fake => (cases::catalogue::<fake::FakeBench>(), None),
        Backend::Qemu => {
            let mut cases = cases::catalogue::<qemu::QemuBench>();
            cases.extend(qemu::catalogue());
            // More would slow each other down until firmware misses its time.
            (cases, Some(4))
        }
        Backend::Ch => {
            eprintln!("berth-conformance: the Cloud Hypervisor backend is not implemented");
            return ExitCode::from(2);
        }
    };
    let trials = cases.into_iter().map(|(name, case)| {
        let transcript = cli
            .record
            .as_ref()
            .map(|dir| dir.join(format!("{name}.jsonl")));
        Trial::test(name, move || {
            if let Some(path) = transcript {
                qemu::record(path);
            }
            case().map_err(|error| format!("{error:#}").into())
        })
    });
    let arguments = Arguments {
        filter: cli.filter,
        test_threads: at_once,
        ..Arguments::default()
    };
    libtest_mimic::run(&arguments, trials.collect()).exit_code()
}
