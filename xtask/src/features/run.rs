use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Case, Target};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub(super) case: Case,
    pub(super) status: String,
    pub(super) reason: Option<String>,
    pub(super) duration_ms: u64,
    pub(super) mode: String,
    pub(super) revision: String,
    pub(super) prebuilt: bool,
    pub(super) host_os: String,
    pub(super) host_arch: String,
    pub(super) started_at: u64,
}

#[derive(Serialize, Deserialize)]
struct Report {
    results: Vec<Outcome>,
}

pub(super) fn load(path: &Path) -> anyhow::Result<Vec<Outcome>> {
    let report: Report = serde_json::from_slice(&fs::read(path)?)?;
    Ok(report.results)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Suite<'a> {
    Conformance(&'a str, &'a str),
    E2e(&'a str, &'a str),
    Package(&'a str, &'a str),
    /// Tests that `just test` runs as well.
    Quick(&'a str, &'a str),
    Nix(&'a str),
}

impl<'a> Suite<'a> {
    fn of(case: &'a Case) -> Self {
        match case.kind.as_str() {
            "scenario" | "contract" | "negative" | "refusal" => {
                Self::Conformance(&case.suite, &case.target)
            }
            "e2e" => Self::E2e(&case.suite, &case.variant),
            "proxy" | "package" => Self::Package(&case.suite, &case.variant),
            "test" | "linux-test" | "macos-test" => Self::Quick(&case.suite, &case.variant),
            "nix" => Self::Nix(&case.suite),
            _ => unreachable!("unknown case kind {}", case.kind),
        }
    }

    fn prebuilt(self) -> bool {
        let set = |key| std::env::var_os(key).is_some_and(|value| !value.is_empty());
        match self {
            Self::E2e("macos" | "physical", _) => true,
            Self::E2e(..) => set("ROOST_FIXTURES") && set("ROOST_BIN_DIR"),
            Self::Conformance(backend, _) => {
                backend != "fake" && set("ROOST_BUNDLE") && set("ROOST_BIN_DIR")
            }
            _ => false,
        }
    }

    fn needs_build(self) -> Option<&'a str> {
        match self {
            Self::E2e(file, _) if file != "physical" && !self.prebuilt() => Some(file),
            _ => None,
        }
    }

    fn args(self, names: BTreeSet<&'a str>, capture: bool) -> Vec<&'a str> {
        let mut args = match self {
            Self::Conformance(_, target) => {
                let mut args = vec!["just", "conformance", target];
                for name in names {
                    args.extend(["--case", name]);
                }
                return args;
            }
            Self::Nix(test) => return vec!["just", "vm", test],
            Self::E2e(suite, variant) => {
                let mut args = vec!["just", "e2e", suite];
                if !variant.is_empty() {
                    args.extend(["--features", variant]);
                }
                args
            }
            Self::Package(package, variant) | Self::Quick(package, variant) => {
                let mut args = vec!["cargo", "nextest", "run", "-p", package];
                if matches!(self, Self::Package(..)) {
                    args.splice(3..3, ["--profile", "e2e"]);
                    args.extend(["--run-ignored", "only"]);
                }
                if !variant.is_empty() {
                    args.extend(["--features", variant]);
                }
                args
            }
        };
        if capture {
            args.extend(["--message-format", "libtest-json-plus"]);
        }
        args.extend(["--", "--exact"]);
        args.extend(names);
        args
    }

    fn collect(
        self,
        root: &Path,
        targets: &[Target],
        cases: &[&Case],
        products: &anyhow::Result<Option<tempfile::TempDir>>,
    ) -> anyhow::Result<(bool, BTreeMap<String, Trial>)> {
        let names = cases.iter().map(|case| case.name.as_str()).collect();
        let args = self.args(names, true);
        let mut run = if matches!(self, Self::Package(..) | Self::Quick(..)) {
            let flags = args.iter().take_while(|s| **s != "--message-format");
            let status = Command::new(root.join("scripts/slot"))
                .current_dir(root)
                .args(["build", "4"])
                .args(flags)
                .arg("--no-run")
                .stdout(Stdio::null())
                .status()?;
            ensure!(status.success(), "probe build failed: {status}");
            let mut slot = Command::new(root.join("scripts/slot"));
            slot.args(match self {
                Self::Quick(..) => ["build", "4"],
                _ => ["vm", "2"],
            });
            slot.arg(args[0]);
            slot
        } else {
            Command::new(args[0])
        };
        run.current_dir(root)
            .args(&args[1..])
            .stderr(Stdio::inherit());
        if self.needs_build().is_some() {
            let dir = products
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e:#}"))?
                .as_ref()
                .context("missing E2E products")?;
            run.env("ROOST_E2E_PRODUCTS", dir.path());
        }
        eprintln!("{}", args.join(" "));
        match self {
            Self::Conformance(backend, _) => {
                let file = tempfile::NamedTempFile::new()?;
                let status = run.arg("--report").arg(file.path()).output()?.status;
                let result: Value =
                    serde_json::from_reader(file).context("missing conformance report")?;
                Ok((
                    status.success(),
                    conformance_trials(backend, targets, &result, cases)?,
                ))
            }
            Self::E2e(..) | Self::Package(..) | Self::Quick(..) => {
                let output = run.env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1").output()?;
                Ok((
                    output.status.success(),
                    nextest_trials(self, &output.stdout)?,
                ))
            }
            Self::Nix(_) => {
                let start = Instant::now();
                let status = run.output()?.status;
                // Nix may reuse a cached derivation, so the elapsed time is the build check.
                let trial = Trial {
                    status: if status.success() { "built" } else { "failed" }.into(),
                    reason: (!status.success()).then(|| status.to_string()),
                    duration_ms: Some(start.elapsed().as_millis() as u64),
                    shows: None,
                };
                Ok((
                    status.success(),
                    cases
                        .iter()
                        .map(|c| (c.name.clone(), trial.clone()))
                        .collect(),
                ))
            }
        }
    }
}

pub(super) fn command(case: &Case) -> String {
    Suite::of(case)
        .args([case.name.as_str()].into(), false)
        .join(" ")
}

#[derive(Clone, Deserialize)]
struct Trial {
    status: String,
    reason: Option<String>,
    duration_ms: Option<u64>,
    shows: Option<Vec<String>>,
}

fn conformance_trials(
    backend: &str,
    targets: &[Target],
    report: &Value,
    cases: &[&Case],
) -> anyhow::Result<BTreeMap<String, Trial>> {
    let ran = targets.iter().find(|target| {
        report["backend"] == target.backend
            && report["accelerator"].as_str() == target.accelerator.as_deref()
            && report["arch"] == target.arch
    });
    let id = &ran.context("a report of an unknown target")?.id;
    ensure!(
        report["backend"] == backend && cases.iter().all(|case| case.target == *id),
        "unexpected conformance target {id}"
    );
    let mut trials = BTreeMap::new();
    for row in report["results"].as_array().context("missing results")? {
        let name = row["name"].as_str().context("missing test name")?;
        ensure!(
            cases.iter().any(|case| case.name == name
                && row["kind"] == case.kind
                && row["refuses"] == serde_json::json!(case.refuses)),
            "unexpected conformance case {name}"
        );
        let trial: Trial = serde_json::from_value(row.clone())?;
        ensure!(
            trial.shows.is_some()
                && matches!(trial.status.as_str(), "passed" | "failed" | "skipped"),
            "incomplete result for {name}"
        );
        ensure!(
            trials.insert(name.to_owned(), trial).is_none(),
            "duplicate case {name}"
        );
    }
    Ok(trials)
}

fn nextest_trials(suite: Suite<'_>, output: &[u8]) -> anyhow::Result<BTreeMap<String, Trial>> {
    let prefix = match suite {
        Suite::E2e(binary, _) => format!("roost-e2e::{binary}$"),
        Suite::Package(package, _) | Suite::Quick(package, _) => format!("{package}::"),
        _ => unreachable!(),
    };
    let mut trials = BTreeMap::new();
    for line in output
        .split(|b| *b == b'\n')
        .filter(|l| l.starts_with(b"{"))
    {
        let row: Value = serde_json::from_slice(line)?;
        if row["type"] != "test" || row["event"] == "started" {
            continue;
        }
        let full_name = row["name"].as_str().context("missing test name")?;
        ensure!(
            full_name.starts_with(&prefix),
            "unexpected test {full_name}"
        );
        let (_, name) = full_name
            .split_once('$')
            .context("expected nextest binary$test name")?;
        let status = match row["event"].as_str() {
            Some("ok") => "passed",
            Some("failed") => "failed",
            Some("ignored") => "skipped",
            _ => anyhow::bail!("unexpected nextest event for {name}"),
        };
        // Guest and daemon logs can contain credentials. Leave those in nextest's local diagnostics.
        let reason = match status {
            "failed" => Some("nextest failed, rerun the exact command for diagnostics".into()),
            "skipped" => Some("ignored by nextest".into()),
            _ => None,
        };
        let trial = Trial {
            status: status.into(),
            reason,
            duration_ms: row["exec_time"]
                .as_f64()
                .map(Duration::try_from_secs_f64)
                .transpose()?
                .map(|d| d.as_millis() as u64),
            shows: None,
        };
        ensure!(
            trials.insert(name.to_owned(), trial).is_none(),
            "ambiguous test name {name}"
        );
    }
    Ok(trials)
}

/// What gives a target its CPUs.
#[derive(PartialEq)]
pub(super) enum Engine {
    Simulation,
    Emulator,
    Kvm,
    Apple,
}

/// A target that is not listed here is an error, because nobody would miss the cases that a wildcard
/// leaves out.
pub(super) fn engine(target: &Target) -> anyhow::Result<Engine> {
    let name = target.accelerator.as_ref().unwrap_or(&target.backend);
    Ok(match name.as_str() {
        "fake" => Engine::Simulation,
        "tcg" => Engine::Emulator,
        "kvm" => Engine::Kvm,
        "hvf" | "vz" => Engine::Apple,
        _ => bail!(
            "the runner does not know which host can run {}, add {name} to `engine` in xtask/src/features/run.rs",
            target.id
        ),
    })
}

fn endpoints<'a>(case: &Case, targets: &'a [Target]) -> anyhow::Result<Vec<&'a Target>> {
    let ids = case.target.split('>').filter(|id| *id != "any");
    ids.map(|id| {
        let target = targets.iter().find(|target| target.id == id);
        target.with_context(|| format!("{} names the unknown target {id}", case.name))
    })
    .collect()
}

/// Why a host cannot run a case.
fn obstacle(
    case: &Case,
    targets: &[Target],
    os: &str,
    arch: &str,
) -> anyhow::Result<Option<String>> {
    if let Suite::Conformance(_, id) = Suite::of(case) {
        let target = targets
            .iter()
            .find(|target| target.id == id)
            .context("unknown conformance target")?;
        let host = target
            .bench_os
            .as_deref()
            .with_context(|| format!("{id} has no conformance bench"))?;
        // Simulation can choose its guest CPU independently of the host.
        let native = engine(target)? != Engine::Simulation;
        return Ok(if native && arch != target.arch {
            Some(format!("{id} needs {host}/{}", target.arch))
        } else {
            (os != host).then(|| format!("{id} needs {host}"))
        });
    }
    let apple = matches!(case.kind.as_str(), "proxy" | "macos-test") || case.suite == "macos";
    let mut reasons = BTreeSet::new();
    for target in endpoints(case, targets)? {
        let (started, needs) = match engine(target)? {
            // The portable ARM fixture forces its guest architecture.
            Engine::Simulation if target.arch == "aarch64" => {
                (!apple || case.target.contains('>'), None)
            }
            Engine::Simulation => (!apple, (case.kind == "e2e").then_some("linux")),
            Engine::Emulator | Engine::Kvm => (!apple, Some("linux")),
            Engine::Apple => (apple, Some("macos")),
        };
        if !started {
            reasons.insert(format!(
                "the suite {} does not start {}",
                case.suite, target.id
            ));
        }
        if let Some(needed) = needs.filter(|needed| (*needed, target.arch.as_str()) != (os, arch)) {
            reasons.insert(format!("{} needs {needed}/{}", target.id, target.arch));
        }
    }
    if case.suite == "physical" {
        // It checks both remote nodes, which may differ from its own host.
        reasons.clear();
        if case.condition != "physical" || case.target != "kvm-x86_64>kvm-x86_64" {
            reasons.insert("the physical suite needs two x86_64 nodes with KVM".into());
        }
    } else if apple && (os, arch) != ("macos", "aarch64") {
        reasons.insert("the test needs a Mac with Apple silicon".into());
    } else if !apple && os != "linux" && case.kind != "test" {
        reasons.insert("the test needs Linux".into());
    } else if case.kind == "nix" && arch != "x86_64" {
        reasons.insert("NixOS tests need an x86_64 host".into());
    }
    let reasons = Vec::from_iter(reasons).join(", ");
    Ok((!reasons.is_empty()).then_some(reasons))
}

fn engines(case: &Case, targets: &[Target]) -> anyhow::Result<Vec<Engine>> {
    let endpoints = endpoints(case, targets)?;
    endpoints.into_iter().map(engine).collect()
}

pub(super) fn mode(case: &Case, targets: &[Target]) -> anyhow::Result<&'static str> {
    let engines = engines(case, targets)?;
    let simulated = engines.contains(&Engine::Simulation);
    Ok(match case.kind.as_str() {
        "e2e" if case.suite == "physical" => "physical",
        "e2e" if case.condition == "direct-qemu" => "direct-qemu",
        "contract" => "contract",
        "refusal" | "scenario"
            if !simulated && case.shows.is_empty() && !case.refuses.is_empty() =>
        {
            "refusal"
        }
        "nix" if engines.contains(&Engine::Emulator) => "emulation",
        _ if case.condition == "host-only" => "host",
        "nix" => "virtual",
        _ if engines.is_empty() => "host",
        _ if engines.iter().all(|engine| *engine == Engine::Simulation) => "simulation",
        _ if simulated => "mixed",
        _ => "guest",
    })
}

pub(super) fn validate(row: &Outcome, targets: &[Target]) -> anyhow::Result<()> {
    let case = &row.case;
    ensure!(
        row.mode == mode(case, targets)?,
        "inconsistent execution mode for {}",
        case.name
    );
    ensure!(
        matches!(
            row.status.as_str(),
            "passed" | "failed" | "skipped" | "not-run" | "conditional" | "built"
        ),
        "unknown result status {}",
        row.status
    );
    if matches!(row.status.as_str(), "passed" | "built" | "conditional") {
        if let Some(why) = obstacle(case, targets, &row.host_os, &row.host_arch)? {
            bail!("incompatible host for {}: {why}", case.target);
        }
        ensure!(
            (row.status == "built") == (case.kind == "nix"),
            "a Nix build cannot prove an uncached test run"
        );
        ensure!(
            (row.status == "conditional") == (case.condition == "conditional"),
            "unconfirmed conditional behavior"
        );
        ensure!(
            !case.shows.is_empty() || !case.refuses.is_empty(),
            "missing claims for {}",
            case.name
        );
    }
    Ok(())
}

fn outcome(
    case: &Case,
    targets: &[Target],
    trial: Option<&Trial>,
    revision: &str,
    started_at: u64,
) -> anyhow::Result<Outcome> {
    let mut result = Outcome {
        case: case.clone(),
        mode: mode(case, targets)?.into(),
        revision: revision.into(),
        prebuilt: case.kind == "proxy"
            || case.condition == "wasmi-image-worker"
            || Suite::of(case).prebuilt(),
        host_os: OS.into(),
        host_arch: ARCH.into(),
        started_at,
        status: "not-run".into(),
        reason: Some("no result from the test runner".into()),
        duration_ms: 0,
    };
    if let Some(trial) = trial {
        result.status.clone_from(&trial.status);
        result.reason.clone_from(&trial.reason);
        result.duration_ms = trial.duration_ms.unwrap_or_default();
        if let Some(shown) = &trial.shows {
            result.case.shows.retain(|k| shown.contains(k));
            result.mode = mode(&result.case, targets)?.into();
            if result.status == "passed"
                && result.case.shows.is_empty()
                && result.case.refuses.is_empty()
            {
                result.status = "skipped".into();
                result.reason = Some("host did not offer the requested capability".into());
            }
        }
        if case.condition == "conditional" && result.status == "passed" {
            result.status = "conditional".into();
            result.reason = Some("test passed, exercised branch unknown".into());
        }
    }
    Ok(result)
}

fn revision(root: &Path) -> anyhow::Result<String> {
    let git = |args: &[&str]| -> anyhow::Result<String> {
        let output = Command::new("git").args(args).current_dir(root).output()?;
        ensure!(output.status.success(), "git {args:?} failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    let mut head = git(&["rev-parse", "HEAD"])?;
    if !git(&["status", "--porcelain"])?.is_empty() {
        head.push_str("-dirty");
    }
    Ok(head)
}

fn fixture_input<'a>(case: &'a Case, targets: &[Target]) -> anyhow::Result<Option<&'a str>> {
    let Some(suite) = Suite::of(case).needs_build() else {
        return Ok(None);
    };
    let engines = engines(case, targets)?;
    Ok(match case.condition.as_str() {
        "xorriso" => Some("+xorriso"),
        "roost-bundle" => Some("+roost-bundle"),
        _ if engines.iter().all(|engine| *engine == Engine::Simulation) => None,
        _ => Some(suite),
    })
}

fn prepare(root: &Path, suites: BTreeSet<&str>) -> anyhow::Result<Option<tempfile::TempDir>> {
    let target = root.join("target");
    fs::create_dir_all(&target)?;
    let products = tempfile::Builder::new()
        .prefix("e2e-bin.")
        .tempdir_in(target)?;
    let status = Command::new("just")
        .current_dir(root)
        .arg("e2e-prepare")
        .arg(products.path())
        .args(suites)
        .stderr(Stdio::inherit())
        .output()?
        .status;
    ensure!(status.success(), "E2E preparation failed: {status}");
    Ok(Some(products))
}

pub(super) fn execute(
    root: &Path,
    targets: &[Target],
    selection: &super::Selection<'_>,
    report: &Path,
) -> anyhow::Result<(Vec<Outcome>, bool)> {
    ensure!(!selection.tests.is_empty(), "no matching tests");
    let revision = revision(root).unwrap_or_else(|_| "unknown".into());
    // Discover an unusable destination before booting the first guest.
    ensure!(!report.is_dir(), "expected a report file");
    let parent = report
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let output = tempfile::NamedTempFile::new_in(parent)?;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut results = Vec::new();
    let mut failed = false;
    for test in &selection.tests {
        let case = test.case;
        if let Some(why) = obstacle(case, targets, OS, ARCH)? {
            let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let mut row = outcome(case, targets, None, &revision, start)?;
            row.status = "skipped".into();
            row.reason = Some(format!("{} cannot run on {OS}/{ARCH}: {why}", case.target));
            results.push(row);
            failed = true;
        } else {
            groups.entry(Suite::of(case)).or_default().push(case);
        }
    }
    let products = if groups.keys().any(|s| s.needs_build().is_some()) {
        let inputs = groups
            .values()
            .flatten()
            .filter_map(|c| fixture_input(c, targets).transpose())
            .collect::<Result<_, _>>()?;
        prepare(root, inputs)
    } else {
        Ok(None)
    };
    for (suite, cases) in groups {
        let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let run = suite.collect(root, targets, &cases, &products);
        let (success, trials, error) = match run {
            Ok((ok, rows)) => (ok, rows, None),
            Err(e) => (false, BTreeMap::new(), Some(format!("{e:#}"))),
        };
        failed |= !success;
        for case in cases {
            let mut row = outcome(case, targets, trials.get(&case.name), &revision, start)?;
            validate(&row, targets)?;
            if error.is_some() {
                row.reason.clone_from(&error);
            }
            if matches!(row.status.as_str(), "not-run" | "failed") {
                failed = true;
                eprintln!(
                    "{} {}: {}",
                    case.target,
                    case.name,
                    row.reason.as_deref().unwrap_or("failed")
                );
                eprintln!("rerun: {}", command(case));
            }
            results.push(row);
        }
    }
    // A case may prove a different feature than the one that selected it.
    let mut saved = Report { results };
    serde_json::to_writer_pretty(&output, &saved)?;
    output.persist(report)?;
    for row in &mut saved.results {
        selection.narrow(row);
    }
    failed |= saved.results.iter().all(|row| row.status == "skipped");
    Ok((saved.results, failed))
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use serde_json::json;

    use super::*;
    use crate::features::{Selection, Test, targets};

    static TARGETS: LazyLock<Vec<Target>> = LazyLock::new(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        targets(&root).unwrap()
    });

    fn mode(case: &Case) -> &'static str {
        super::mode(case, &TARGETS).unwrap()
    }

    fn outcome(case: &Case, trial: Option<&Trial>) -> Outcome {
        super::outcome(case, &TARGETS, trial, "test", 0).unwrap()
    }

    fn runnable(case: &Case, os: &str, arch: &str) -> bool {
        obstacle(case, &TARGETS, os, arch).unwrap().is_none()
    }

    fn snapshot(target: &str) -> Case {
        Case {
            target: target.into(),
            kind: "e2e".into(),
            suite: "macos".into(),
            name: "disk::rollback".into(),
            shows: vec!["snapshot.rollback".into()],
            ..Case::default()
        }
    }

    #[test]
    fn batch_by_suite_and_build_variant() {
        let mut case = snapshot("vz-arm64");
        assert_eq!(command(&case), "just e2e macos -- --exact disk::rollback");
        let before = case.clone();
        case.variant = "wasmi-image-worker".into();
        let suite = Suite::of(&case);
        assert_ne!(Suite::of(&before), suite);
        let names = ["disk::rollback", "disk::create", "disk::rollback"].into();
        assert_eq!(
            suite.args(names, true).join(" "),
            "just e2e macos --features wasmi-image-worker --message-format libtest-json-plus -- --exact disk::create disk::rollback"
        );
        assert_eq!(
            Suite::Conformance("fake", "fake-x86_64").args(["a", "b"].into(), true),
            [
                "just",
                "conformance",
                "fake-x86_64",
                "--case",
                "a",
                "--case",
                "b"
            ]
        );
    }

    #[test]
    fn different_targets_of_one_backend_run_separately() -> anyhow::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut targets = targets(&root)?;
        let mut case = Case {
            kind: "scenario".into(),
            suite: "qemu".into(),
            name: "pause".into(),
            ..snapshot("kvm-x86_64")
        };
        let linux = case.clone();
        case.target = "hvf-arm64".into();
        let apple = targets
            .iter_mut()
            .find(|t| t.id == case.target)
            .context("HVF")?;
        apple.bench_os = Some("macos".into());
        apple.no_cases = None;
        assert_ne!(Suite::of(&linux), Suite::of(&case));
        assert_eq!(command(&linux), "just conformance kvm-x86_64 --case pause");
        assert_eq!(command(&case), "just conformance hvf-arm64 --case pause");
        assert!(obstacle(&case, &targets, "macos", "aarch64")?.is_none());
        assert!(obstacle(&case, &targets, "linux", "aarch64")?.is_some());
        assert!(obstacle(&case, &targets, "macos", "x86_64")?.is_some());
        Ok(())
    }

    #[test]
    fn a_quick_test_runs_without_the_ignored_ones() {
        let mut case = Case {
            target: "any".into(),
            kind: "test".into(),
            suite: "roost-types".into(),
            name: "tests::parses".into(),
            ..Case::default()
        };
        assert_eq!(
            command(&case),
            "cargo nextest run -p roost-types -- --exact tests::parses"
        );
        assert!(runnable(&case, "linux", "x86_64") && runnable(&case, "macos", "aarch64"));
        case.target = "kvm-arm64".into();
        assert!(!runnable(&case, "macos", "aarch64"));
        case.kind = "macos-test".into();
        case.target = "any".into();
        assert!(!runnable(&case, "linux", "x86_64") && runnable(&case, "macos", "aarch64"));
        case.kind = "package".into();
        assert_eq!(
            command(&case),
            "cargo nextest run --profile e2e -p roost-types --run-ignored only -- --exact tests::parses"
        );
    }

    #[test]
    fn distinguish_simulations_and_check_every_endpoint() {
        let mut case = snapshot("vz-arm64>hvf-arm64");
        assert!(runnable(&case, "macos", "aarch64"));
        assert!(!runnable(&case, "linux", "aarch64"));
        assert!(!runnable(&case, "macos", "x86_64"));
        case.target = "vz-arm64>kvm-arm64".into();
        assert!(!runnable(&case, "macos", "aarch64"));
        case.suite = "disk".into();
        case.target = "fake-x86_64>fake-arm64".into();
        assert!(runnable(&case, "linux", "x86_64"));
        assert!(!runnable(&case, "linux", "aarch64"));
        assert_eq!(mode(&case), "simulation");
        case.target = "fake-arm64>fake-arm64".into();
        assert!(runnable(&case, "linux", "x86_64"));
        case.target = "kvm-arm64".into();
        assert!(!runnable(&case, "linux", "x86_64"));
        assert!(runnable(&case, "linux", "aarch64"));
        case.suite = "physical".into();
        case.target = "kvm-x86_64>kvm-x86_64".into();
        assert!(!runnable(&case, "linux", "x86_64"));
        case.condition = "physical".into();
        assert!(runnable(&case, "macos", "aarch64"));
        assert_eq!(mode(&case), "physical");
    }

    #[test]
    fn distinguish_refusals_and_prebuilt_helpers() {
        let mut case = snapshot("kvm-x86_64");
        case.kind = "scenario".into();
        case.suite = "qemu".into();
        case.refuses = std::mem::take(&mut case.shows);
        assert_eq!(mode(&case), "refusal");
        case.kind = "proxy".into();
        case.suite = "roost-vmm-proxy".into();
        assert!(outcome(&case, None).prebuilt);
    }

    #[test]
    fn refuse_impossible_evidence() {
        let mut case = snapshot("tcg-x86_64>tcg-x86_64");
        case.kind = "nix".into();
        case.suite = "moving".into();
        assert!(!runnable(&case, "linux", "aarch64"));
        let mut row = outcome(&case, None);
        row.host_os = "linux".into();
        row.host_arch = "x86_64".into();
        row.status = "built".into();
        assert_eq!(row.mode, "emulation");
        assert!(validate(&row, &TARGETS).is_ok());
        row.status = "passed".into();
        assert!(validate(&row, &TARGETS).is_err());
        row.mode = "physical".into();
        assert!(validate(&row, &TARGETS).is_err());
    }

    #[test]
    fn the_runner_knows_every_target() -> anyhow::Result<()> {
        for target in TARGETS.iter() {
            engine(target)?;
        }
        let mut other = targets(&Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))?.remove(0);
        other.accelerator = Some("other".into());
        let error = engine(&other).err().context("other is known")?;
        assert!(error.to_string().contains("add other to `engine`"));
        // Nobody may take it for a real guest.
        assert!(super::mode(&snapshot(&other.id), &[other]).is_err());
        assert!(obstacle(&snapshot("vz-arm64>typo"), &TARGETS, OS, ARCH).is_err());
        Ok(())
    }

    #[test]
    fn a_skipped_case_names_what_the_host_lacks() -> anyhow::Result<()> {
        let mut case = snapshot("kvm-arm64");
        let why = |case: &Case, os, arch| {
            obstacle(case, &TARGETS, os, arch).map(Option::unwrap_or_default)
        };
        assert_eq!(
            why(&case, "macos", "aarch64")?,
            "kvm-arm64 needs linux/aarch64, the suite macos does not start kvm-arm64"
        );
        case.suite = "disk".into();
        assert_eq!(
            why(&case, "macos", "x86_64")?,
            "kvm-arm64 needs linux/aarch64, the test needs Linux"
        );
        case.suite = "physical".into();
        assert!(why(&case, "linux", "aarch64")?.contains("two x86_64 nodes"));
        Ok(())
    }

    #[test]
    fn an_unsupported_target_is_reported_even_when_the_command_fails() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let report = directory.path().join("reports/outcomes.json");
        // No host is both.
        let case = snapshot("vz-arm64>kvm-arm64");
        let selection = Selection {
            tests: vec![Test::new(&case, &TARGETS)?],
            ..Default::default()
        };
        let (results, failed) = execute(directory.path(), &TARGETS, &selection, &report)?;
        assert!(failed);
        let rows = load(&report)?;
        assert_eq!(results[0].case, rows[0].case);
        assert_eq!(rows[0].status, "skipped");
        assert_eq!(rows[0].duration_ms, 0);
        let reason = rows[0].reason.as_deref().unwrap_or_default();
        assert!(reason.contains("does not start kvm-arm64"), "{reason}");
        Ok(())
    }

    #[test]
    fn nextest_needs_a_terminal_event_for_the_exact_case() -> anyhow::Result<()> {
        let events = br#"{"type":"suite","event":"started","test_count":4}
{"type":"test","event":"started","name":"roost-e2e::macos$disk::rollback"}
{"type":"test","event":"ok","name":"roost-e2e::macos$disk::rollback_all","exec_time":0.125}
{"type":"test","event":"ignored","name":"roost-e2e::macos$other"}
{"type":"test","event":"failed","name":"roost-e2e::macos$fail","stdout":"sensitive logs"}
{"type":"suite","event":"failed","passed":1}"#;
        let mut case = snapshot("vz-arm64");
        let trials = nextest_trials(Suite::of(&case), events)?;
        assert_eq!(outcome(&case, trials.get(&case.name)).status, "not-run");
        assert_eq!(trials["other"].status, "skipped");
        assert_eq!(trials["fail"].status, "failed");
        assert!(
            !trials["fail"]
                .reason
                .as_deref()
                .is_some_and(|s| s.contains("sensitive"))
        );
        case.name.push_str("_all");
        let passed = outcome(&case, trials.get(&case.name));
        assert_eq!(passed.status, "passed");
        assert_eq!(passed.duration_ms, 125);
        case.condition = "conditional".into();
        assert_eq!(outcome(&case, trials.get(&case.name)).status, "conditional");
        assert!(nextest_trials(Suite::E2e("disk", ""), events).is_err());
        Ok(())
    }

    #[test]
    fn a_negative_case_can_pass_without_any_positive_claims() -> anyhow::Result<()> {
        let case = Case {
            kind: "negative".into(),
            suite: "fake".into(),
            target: "fake-x86_64".into(),
            name: "without::lifecycle.pause".into(),
            refuses: vec!["lifecycle.pause".into()],
            ..Case::default()
        };
        let mut report = json!({
            "backend":"fake", "accelerator":null, "arch":"x86_64",
            "results":[{"kind":"negative", "name":case.name, "status":"passed",
                        "shows":[], "refuses":case.refuses}]
        });
        let trials = conformance_trials("fake", &TARGETS, &report, &[&case])?;
        let row = outcome(&case, trials.get(&case.name));
        assert_eq!(row.mode, "simulation");
        assert_eq!(row.status, "passed");
        assert!(row.case.shows.is_empty());
        report["results"][0]["refuses"] = json!([]);
        assert!(conformance_trials("fake", &TARGETS, &report, &[&case]).is_err());
        Ok(())
    }

    #[test]
    fn conformance_report_narrows_evidence_to_the_runtime_offer() -> anyhow::Result<()> {
        let case = Case {
            kind: "scenario".into(),
            suite: "qemu".into(),
            name: "hardware_is_as_declared".into(),
            shows: vec!["abi.mac".into(), "abi.smbios".into()],
            ..snapshot("kvm-x86_64")
        };
        let mut report = json!({
            "backend": "qemu", "accelerator": "kvm", "arch": "x86_64",
            "results": [{"kind":"scenario", "name":case.name, "shows":["abi.mac"], "refuses":[],
                         "status":"passed", "duration_ms":17}]
        });
        let trials = conformance_trials("qemu", &TARGETS, &report, &[&case])?;
        let row = outcome(&case, trials.get(&case.name));
        assert_eq!(row.case.shows, ["abi.mac"]);
        let file = tempfile::NamedTempFile::new()?;
        serde_json::to_writer(&file, &Report { results: vec![row] })?;
        assert_eq!(load(file.path())?[0].duration_ms, 17);
        report["results"][0]["shows"] = json!([]);
        let trials = conformance_trials("qemu", &TARGETS, &report, &[&case])?;
        assert_eq!(outcome(&case, trials.get(&case.name)).status, "skipped");
        report["results"][0]["shows"] = Value::Null;
        assert!(conformance_trials("qemu", &TARGETS, &report, &[&case]).is_err());
        report["results"][0]["shows"] = json!(["abi.mac"]);
        report["arch"] = json!("aarch64");
        assert!(conformance_trials("qemu", &TARGETS, &report, &[&case]).is_err());
        Ok(())
    }
}
