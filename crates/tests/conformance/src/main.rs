//! Runs one catalogue of cases against a backend. `BERTH_BUNDLE` names the runtime's manifest, and
//! `BERTH_BIN_DIR` the directory with `berth-launch`.

mod bench;
mod capabilities;
mod cases;
mod fake;
mod guest;
mod namespace;
mod net;
mod qemu;

use std::{path::PathBuf, process::ExitCode};

use anyhow::{Context, ensure};
use berth_caps::Cap;
use clap::{Parser, ValueEnum};
use libtest_mimic::{Arguments, Completion, Failed, Trial};

use crate::{bench::Bench, cases::Case};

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

fn main() -> anyhow::Result<ExitCode> {
    if let Some(ended) = net::serve() {
        return Ok(ended);
    }
    let cli = Cli::parse();
    let (trials, at_once) = match cli.backend {
        Backend::Fake => {
            let mut trials = trials::<fake::FakeBench>(Vec::new, &cli)?;
            trials.extend(Cap::ALL.iter().map(|&cap| a_lack_is_refused(cap)));
            (trials, None)
        }
        // More would slow each other down until firmware misses its time.
        Backend::Qemu => {
            let trials = trials::<qemu::QemuBench>(qemu::catalogue, &cli)?;
            (trials, Some(4))
        }
        Backend::Ch => {
            eprintln!("berth-conformance: the Cloud Hypervisor backend is not implemented");
            return Ok(ExitCode::from(2));
        }
    };
    let arguments = Arguments {
        filter: cli.filter,
        test_threads: at_once,
        ..Arguments::default()
    };
    Ok(libtest_mimic::run(&arguments, trials).exit_code())
}

/// Each case, and for each capability whether it is proven or refused.
fn trials<B: Bench>(own: fn() -> Vec<Case>, cli: &Cli) -> anyhow::Result<Vec<Trial>> {
    let all = move || {
        let mut cases = cases::catalogue::<B>();
        cases.extend(own());
        cases
    };
    let mut wanted = all();
    if let Some(filter) = &cli.filter {
        wanted.retain(|case| case.name.contains(filter));
    }
    // A case that starts this program again in a namespace has no place there to ask the host.
    let offer = (wanted.iter().any(|case| case.shape.is_some()))
        .then(bench::offer::<B>)
        .transpose()?;
    let capabilities = Cap::ALL.iter().map(move |&cap| {
        let name = format!("capability::{cap}");
        Trial::ignorable_test(name, move || {
            told(capabilities::is_proven_or_refused::<B>(cap, &all()))
        })
    });
    let cases = wanted.into_iter().map(|case| {
        let transcript = (cli.record.as_ref()).map(|dir| dir.join(format!("{}.jsonl", case.name)));
        let lacks = offer.as_ref().and_then(|offer| case.lacks(offer));
        Trial::ignorable_test(case.name, move || {
            if let Some(why) = lacks {
                return Ok(Completion::ignored_with(why));
            }
            if let Some(path) = transcript {
                qemu::record(path);
            }
            told((case.run)().map(|()| Completion::Completed))
        })
    });
    Ok(capabilities.chain(cases).collect())
}

/// Shows on the fake what a backend without the capability has to do, and that the refusals above
/// would notice one that does not.
fn a_lack_is_refused(cap: Cap) -> Trial {
    Trial::ignorable_test(format!("without::{cap}"), move || {
        let result = fake::without(cap, || {
            let offer = bench::offer::<fake::FakeBench>()?;
            ensure!(offer.has(cap).is_err(), "the fake still offers {cap}");
            for case in cases::catalogue::<fake::FakeBench>() {
                // It may run without it too, and then has to see that it is not there.
                if case.shows.contains(&cap) && case.lacks(&offer).is_none() {
                    (case.run)().context(case.name)?;
                }
            }
            capabilities::is_refused::<fake::FakeBench>(cap)
        });
        told(result)
    })
}

fn told(result: anyhow::Result<Completion>) -> Result<Completion, Failed> {
    result.map_err(|error| format!("{error:#}").into())
}
