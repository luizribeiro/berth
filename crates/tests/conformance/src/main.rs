//! Runs one catalogue of cases against a backend. `ROOST_BUNDLE` names the runtime's manifest, and
//! `ROOST_BIN_DIR` the directory with `roost-launch`.

mod bench;
mod capabilities;
mod cases;
mod fake;
mod guest;
mod namespace;
mod net;
mod qemu;
mod report;

use std::{path::PathBuf, process::ExitCode};

use anyhow::{Context, ensure};
use clap::Parser;
use libtest_mimic::{Arguments, Completion};
use roost_caps::{Cap, CapSet};

use crate::{bench::Bench, cases::Case, report::Report};

#[derive(Debug, Parser)]
struct Cli {
    /// Exact target ID. `just conformance` also takes the name of a backend.
    #[arg(value_parser = select)]
    target: Suite,
    /// Match test names by substring. Matching a capability also selects its evidence.
    filter: Option<String>,
    /// Run the cases demonstrating this capability or check its refusal.
    #[arg(long, conflicts_with = "filter")]
    cap: Option<Cap>,
    /// Run only named cases. Repeat for more than one exact name. Use
    /// `refusal::<capability>` to check a refusal only when the host lacks it.
    #[arg(long = "case", value_name = "NAME", conflicts_with_all = ["filter", "cap"])]
    cases: Vec<String>,
    /// List matching tests without probing the host or running a guest.
    #[arg(long)]
    list: bool,
    /// Write the host offer and individual test results as JSON.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Write what was said to QEMU to `<case>.jsonl` in this directory.
    #[arg(long)]
    record: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct Suite {
    id: String,
    run: fn(&Cli, Vec<Case>, Option<usize>) -> anyhow::Result<ExitCode>,
    cases: fn() -> Vec<Case>,
    threads: Option<usize>,
}

impl Suite {
    fn new<B: Bench>(cases: fn() -> Vec<Case>, threads: Option<usize>) -> Self {
        Self {
            id: B::id(),
            run: run::<B>,
            cases,
            threads,
        }
    }
}

fn suites() -> Vec<Suite> {
    vec![
        Suite::new::<fake::FakeBench>(Vec::new, None),
        // More would slow each other down until firmware misses its time.
        Suite::new::<qemu::QemuBench>(qemu::catalogue, Some(4)),
    ]
}

fn select(name: &str) -> Result<Suite, String> {
    let suites = suites();
    let found = suites.iter().find(|suite| suite.id == name);
    found.cloned().ok_or_else(|| {
        let ids: Vec<_> = suites.into_iter().map(|suite| suite.id).collect();
        format!(
            "no conformance bench for {name}, available targets are {}",
            ids.join(", ")
        )
    })
}

fn main() -> anyhow::Result<ExitCode> {
    if let Some(ended) = net::serve() {
        return Ok(ended);
    }
    let cli = Cli::parse();
    let suite = &cli.target;
    (suite.run)(&cli, (suite.cases)(), suite.threads)
}

fn run<B: Bench>(
    cli: &Cli,
    own: Vec<Case>,
    test_threads: Option<usize>,
) -> anyhow::Result<ExitCode> {
    let mut cases = cases::catalogue::<B>();
    cases.extend(own);
    let with_negatives = cli.target.id == fake::FakeBench::id() && cli.cap.is_none();
    let negatives = Cap::ALL
        .iter()
        .copied()
        .filter(|_| with_negatives)
        .map(|cap| (format!("without::{cap}"), cap));
    let mut refusals = CapSet::new();
    for name in &cli.cases {
        if let Some(key) = name.strip_prefix("refusal::") {
            refusals.insert(key.parse()?);
            continue;
        }
        ensure!(
            cases.iter().any(|case| case.name == name)
                || negatives.clone().any(|(key, _)| key == *name),
            "unknown case {name}, use --list to see available tests"
        );
    }
    let matches = |name: &str| {
        if cli.cases.is_empty() {
            cli.filter
                .as_ref()
                .is_none_or(|filter| name.contains(filter))
        } else {
            cli.cases.iter().any(|case| case == name)
        }
    };
    let caps: CapSet = Cap::ALL
        .iter()
        .copied()
        .filter(|&cap| {
            cli.cap.is_none_or(|key| key == cap) && matches(&format!("capability::{cap}"))
        })
        .collect();
    cases.retain(|case| {
        (cli.cap.is_none() && matches(case.name)) || case.shows.iter().any(|cap| caps.contains(cap))
    });
    // A case that starts this program again in a namespace has no place there to ask the host.
    let probe = !caps.is_empty()
        || !refusals.is_empty()
        || cases.iter().any(|case| case.shape.is_some())
        || (!cli.cases.is_empty() && cli.report.is_some());
    let offer = (!cli.list && probe).then(bench::offer::<B>).transpose()?;
    let mut report = Report::new(offer.as_ref());
    let mut trials = Vec::new();
    for cap in caps {
        trials.push(capabilities::trial::<B>(
            &mut report,
            cap,
            offer.as_ref(),
            &cases,
        ));
    }
    for cap in refusals {
        trials.push(capabilities::refusal::<B>(&mut report, cap, offer.as_ref()));
    }
    for case in cases {
        let transcript = cli
            .record
            .as_ref()
            .map(|dir| dir.join(format!("{}.jsonl", case.name)));
        let lacks = offer.as_ref().and_then(|offer| case.lacks(offer));
        let kind = if case.contract {
            "contract"
        } else {
            "scenario"
        };
        // The hardware inspection can run even when only some identity features are available.
        let shows: Vec<_> = case
            .shows
            .iter()
            .map(|cap| cap.key())
            .chain(case.checks.iter().copied())
            .filter(|key| match (&offer, key.parse::<Cap>()) {
                (Some(offer), Ok(cap)) => offer.has(cap).is_ok(),
                _ => true,
            })
            .collect();
        trials.push(report.trial(case.name, kind, shows, case.refuses, move || {
            if let Some(why) = lacks {
                return Ok(Completion::ignored_with(why));
            }
            if let Some(path) = transcript {
                qemu::record(path);
            }
            (case.run)()?;
            Ok(Completion::Completed)
        }));
    }
    for (name, cap) in negatives {
        if matches(&name) {
            trials.push(report.trial(name, "negative", [], [cap.key()], move || {
                a_lack_is_refused(cap)
            }));
        }
    }
    ensure!(
        !trials.is_empty(),
        "no matching tests, use --list to see available tests"
    );
    let arguments = Arguments {
        list: cli.list,
        // An intentionally failed nested trial would print a second, contradictory test result.
        #[cfg(test)]
        logfile: Some("/dev/null".into()),
        test_threads,
        ..Arguments::default()
    };
    let result = libtest_mimic::run(&arguments, trials);
    if let Some(path) = &cli.report {
        report.write::<B>(path, offer.as_ref(), cli.list)?;
    }
    Ok(if report.blocked() {
        ExitCode::FAILURE
    } else {
        result.exit_code()
    })
}

/// Shows on the fake what a backend without the capability has to do, and that the refusals above
/// would notice one that does not.
fn a_lack_is_refused(cap: Cap) -> anyhow::Result<Completion> {
    fake::without(cap, || {
        let offer = bench::offer::<fake::FakeBench>()?;
        ensure!(offer.has(cap).is_err(), "the fake still offers {cap}");
        for case in cases::catalogue::<fake::FakeBench>() {
            // It may run without it too, and then has to see that it is not there.
            if case.shows.contains(&cap) && case.lacks(&offer).is_none() {
                (case.run)().context(case.name)?;
            }
        }
        capabilities::is_refused::<fake::FakeBench>(cap)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn every_bench_is_listed_and_only_its_exact_id_selects_it() {
        let matrix: Value = serde_json::from_str(include_str!("../catalogue.json")).unwrap();
        let targets = matrix["targets"].as_array().unwrap();
        let available: Vec<_> = targets
            .iter()
            .filter(|target| target["no_cases"].is_null())
            .collect();
        assert_eq!(suites().len(), available.len());
        for target in targets {
            let id = target["id"].as_str().unwrap();
            let backend = target["backend"].as_str().unwrap();
            let selected = select(id).ok().map(|suite| suite.id);
            let expected = target["no_cases"].is_null().then_some(id);
            assert_eq!(selected.as_deref(), expected);
            assert!(select(backend).is_err(), "{backend} is no target ID");
        }
        for (backend, id) in matrix["shorthands"].as_object().unwrap() {
            let target = available.iter().find(|t| t["id"] == *id).unwrap();
            assert_eq!(target["backend"], backend.as_str());
            assert!(select(id.as_str().unwrap()).is_ok());
        }
        assert!(select("kvm-typo").is_err());
    }

    fn results(args: &[&str], own: Vec<Case>, expected: ExitCode) -> Value {
        let mut cli = Cli::parse_from(
            ["roost-conformance"]
                .into_iter()
                .chain(args.iter().copied()),
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        cli.report = Some(file.path().into());
        let mut cases = (cli.target.cases)();
        cases.extend(own);
        let exit = (cli.target.run)(&cli, cases, Some(1));
        assert_eq!(exit.unwrap(), expected);
        serde_json::from_reader(file).unwrap()
    }

    #[test]
    fn both_capability_selectors_include_the_case_even_without_a_host() {
        let legacy = results(
            &["kvm-x86_64", "capability::lifecycle.pause", "--list"],
            vec![],
            ExitCode::SUCCESS,
        );
        let by_key = results(
            &["kvm-x86_64", "--cap", "lifecycle.pause", "--list"],
            vec![],
            ExitCode::SUCCESS,
        );
        assert_eq!(legacy, by_key);
        assert!(by_key["offer"].is_null());
        assert_eq!(by_key["accelerator"], "kvm");
        let cases = by_key["results"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        assert!(cases.iter().all(|case| case["status"] == "not-run"));
        assert_eq!(cases[1]["name"], "pause_stops_the_guest");
    }

    #[test]
    fn exact_case_selection_runs_once_and_rejects_partial_matches() {
        let report = results(
            &[
                "fake-x86_64",
                "--list",
                "--case",
                "pause_stops_the_guest",
                "--case",
                "reset_boots_again",
                "--case",
                "reset_boots_again",
            ],
            vec![],
            ExitCode::SUCCESS,
        );
        let rows = report["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "pause_stops_the_guest");
        assert_eq!(rows[1]["name"], "reset_boots_again");
        assert!(rows.iter().all(|row| row["duration_ms"].is_null()));

        let cli = Cli::parse_from([
            "roost-conformance",
            "fake-x86_64",
            "--list",
            "--case",
            "pause_stops_the_guest",
            "--case",
            "reset",
        ]);
        assert!(run::<fake::FakeBench>(&cli, Vec::new(), None).is_err());
    }

    #[test]
    fn a_mapping_cannot_hide_a_failed_scenario() {
        let broken =
            Case::new("broken", &[], || anyhow::bail!("too slow")).shows(&[Cap::CpuWeight]);
        let report = results(
            &["fake-x86_64", "--cap", "cpu.weight"],
            vec![broken],
            ExitCode::from(101),
        );
        assert_eq!(report["backend"], "fake");
        assert_eq!(report["arch"], "x86_64");
        let rows = &report["results"];
        assert_eq!(rows[0]["kind"], "mapping");
        assert_eq!(rows[1]["kind"], "scenario");
        assert_eq!(rows[1]["status"], "failed");
        assert_eq!(rows[1]["reason"], "too slow");
        assert!(rows[1]["duration_ms"].is_u64());
    }

    #[test]
    fn a_blocked_host_cannot_prove_a_refusal_or_run_a_guest() {
        type B = fake::FakeBench;
        let mut offer = bench::offer::<B>().unwrap();
        offer.blocked.push("no accelerator".into());
        let mut report = Report::new(Some(&offer));
        let trials = vec![
            capabilities::trial::<B>(&mut report, Cap::Pause, Some(&offer), &[]),
            capabilities::refusal::<B>(&mut report, Cap::DirectKernel, Some(&offer)),
            report.trial("guest", "scenario", [], [], || panic!("blocked")),
        ];
        let result = libtest_mimic::run(&Arguments::default(), trials);
        assert_eq!(result.num_ignored, 3);
        assert!(report.blocked());
    }

    #[test]
    fn an_exact_refusal_does_not_select_the_positive_scenarios() {
        let offered = "refusal::lifecycle.pause";
        let absent = "refusal::boot.direct-kernel";
        let listed = results(
            &["kvm-x86_64", "--list", "--case", offered],
            vec![],
            ExitCode::SUCCESS,
        );
        assert!(listed["offer"].is_null());
        let cases = listed["results"].as_array().unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0]["name"], offered);
        assert_eq!(cases[0]["status"], "not-run");

        let report = results(
            &[
                "fake-x86_64",
                "--case",
                offered,
                "--case",
                absent,
                "--case",
                absent,
            ],
            vec![],
            ExitCode::SUCCESS,
        );
        let rows = report["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (name, status) in [(offered, "skipped"), (absent, "passed")] {
            let row = rows.iter().find(|row| row["name"] == name).unwrap();
            assert_eq!(row["kind"], "refusal");
            assert_eq!(row["status"], status);
            assert_eq!(row["shows"], serde_json::json!([]));
            assert_eq!(
                row["refuses"],
                serde_json::json!([name.trim_start_matches("refusal::")])
            );
        }
    }

    #[test]
    fn forced_absence_is_executable_only_on_the_fake() {
        let name = "without::boot.direct-kernel";
        let report = results(&["fake-x86_64", "--case", name], vec![], ExitCode::SUCCESS);
        assert_eq!(report["arch"], "x86_64");
        let rows = report["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["name"], name);
        assert_eq!(row["kind"], "negative");
        assert_eq!(row["status"], "passed");
        assert_eq!(row["shows"], serde_json::json!([]));
        assert_eq!(row["refuses"], serde_json::json!(["boot.direct-kernel"]));

        let cli = Cli::parse_from(["roost-conformance", "kvm-x86_64", "--list", "--case", name]);
        assert!(run::<qemu::QemuBench>(&cli, qemu::catalogue(), None).is_err());
    }

    #[test]
    fn contract_refusal_and_external_results_are_distinct() {
        for (filter, kind, status) in [
            ("capability::cpu.weight", "external", "skipped"),
            ("capability::boot.direct-kernel", "refusal", "passed"),
            ("without::boot.direct-kernel", "negative", "passed"),
            ("no_field_of_a_spec_is_ignored", "contract", "passed"),
        ] {
            let report = results(&["fake-x86_64", filter], vec![], ExitCode::SUCCESS);
            let rows = report["results"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["kind"], kind);
            assert_eq!(rows[0]["status"], status);
        }
    }

    #[test]
    fn unmatched_selectors_fail() {
        let args = ["roost-conformance", "fake-x86_64", "--cap", "absent"];
        assert!(Cli::try_parse_from(args).is_err());
        let cli = Cli::parse_from(["roost-conformance", "fake-x86_64", "absent"]);
        assert!(run::<fake::FakeBench>(&cli, Vec::new(), None).is_err());
        let cli = Cli::parse_from([
            "roost-conformance",
            "fake-x86_64",
            "--case",
            "refusal::absent",
        ]);
        assert!(run::<fake::FakeBench>(&cli, Vec::new(), None).is_err());
    }
}
