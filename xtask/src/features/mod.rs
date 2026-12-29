mod inputs;
mod reference;
mod run;
mod scan;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use roost_api::{AuthKind, ops::OPS};
use roost_caps::Cap;
use roost_types::StorageCapability;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(clap::Args, Default)]
pub(super) struct Options {
    /// A feature key or family, such as vm.snapshot.
    #[arg(long)]
    feature: Option<String>,
    /// Backend or accelerator, such as qemu, kvm, hvf, vz or fake.
    #[arg(long)]
    backend: Option<String>,
    /// Exact configuration, or a directed pair like 'vz-arm64>hvf-arm64'.
    #[arg(long)]
    target: Option<String>,
    /// Select one exact test name, including its Rust module path.
    #[arg(long)]
    test: Option<String>,
    /// Limit tests to local, virtual or physical environments.
    #[arg(long, value_parser = ["local", "virtual", "physical"])]
    env: Option<String>,
    /// Show features without a positive behavioral test in this selection.
    #[arg(long, conflicts_with = "run")]
    missing_tests: bool,
    /// Check the names of the Rust tests against a list from nextest.
    #[arg(long)]
    compiled: Option<PathBuf>,
    /// Print the full catalogue as JSON.
    #[arg(long)]
    json: bool,
    /// Execute selected tests. Physical hosts require --env physical.
    #[arg(long, requires = "report", conflicts_with = "results")]
    run: bool,
    /// Save execution results, including failures.
    #[arg(long, requires = "run")]
    report: Option<PathBuf>,
    /// Show observations from a saved report. Repeat to compare runs.
    #[arg(long)]
    results: Vec<PathBuf>,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
struct Case {
    target: String,
    kind: String,
    suite: String,
    name: String,
    variant: String,
    shows: Vec<String>,
    refuses: Vec<String>,
    condition: String,
    /// The Cargo target that has a Rust test. Older reports do not name it.
    #[serde(default)]
    binary: Option<scan::Binary>,
    /// The only architecture whose builds have the test. `target` says which one a guest has.
    #[serde(default)]
    needs_host_arch: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    without_features: BTreeSet<String>,
    #[serde(default, deserialize_with = "requirements")]
    needs_env: Vec<String>,
    /// The file and line of the claims, for errors.
    #[serde(skip)]
    place: String,
    #[serde(skip)]
    is_macos: bool,
}

// Older reports use a single name or null.
fn requirements<'de, D: serde::Deserializer<'de>>(reader: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Names {
        Several(Vec<String>),
        One(Option<String>),
    }

    Ok(match Names::deserialize(reader)? {
        Names::Several(names) => names,
        Names::One(name) => name.into_iter().collect(),
    })
}

impl Case {
    fn file(&self) -> &str {
        self.place
            .rsplit_once(':')
            .map_or(&self.place, |(file, _)| file)
    }

    fn environment(&self) -> &'static str {
        if self.suite == "physical" {
            "physical"
        } else if self.kind == "nix" {
            "virtual"
        } else {
            "local"
        }
    }

    fn supports(&self, key: &str) -> bool {
        self.shows.iter().any(|k| k == key)
    }

    fn behavioral(&self) -> bool {
        self.kind != "contract" && self.condition != "conditional"
    }

    fn behavior(&self, key: &str) -> bool {
        self.behavioral() && self.supports(key)
    }

    fn covers(&self, key: &str) -> bool {
        self.supports(key) || self.refuses.iter().any(|k| k == key)
    }

    fn matches(&self, result: &Case) -> bool {
        // The suite of an end-to-end test is its binary, also in a report that does not name one.
        let is_named_by_suite = self.kind == "e2e" && result.binary.is_none();
        self.target == result.target
            && self.kind == result.kind
            && self.suite == result.suite
            && self.variant == result.variant
            && self.name == result.name
            && (is_named_by_suite || self.binary == result.binary)
            && self.needs_host_arch == result.needs_host_arch
            && self.without_features == result.without_features
            && self.needs_env == result.needs_env
            && self.condition == result.condition
            && self.refuses == result.refuses
            && result.shows.iter().all(|k| self.supports(k))
    }
}

fn counts<'a>(key: &str, cases: impl Iterator<Item = &'a Case>) -> (usize, usize) {
    let (mut shows, mut refuses) = (0, 0);
    for case in cases {
        shows += usize::from(case.behavior(key));
        refuses += usize::from(case.refuses.iter().any(|k| k == key));
    }
    (shows, refuses)
}

#[derive(Deserialize)]
struct Commands {
    commands: Vec<Cmd>,
}

#[derive(Deserialize)]
struct Cmd {
    path: String,
    about: String,
    /// What it is for, and not what it needs on the way.
    #[serde(default)]
    operations: Vec<String>,
}

#[derive(Deserialize)]
struct Matrix {
    targets: Vec<Target>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Execution {
    Simulation,
    Emulation,
    Hardware,
}

#[derive(Deserialize, Serialize)]
struct Target {
    id: String,
    backend: String,
    accelerator: Option<String>,
    arch: String,
    execution: Execution,
    /// The system that its guests need. A simulation has none, even if its bench needs one.
    host_os: Option<String>,
    /// Host of the standalone conformance bench, if there is one.
    bench_os: Option<String>,
    offers: BTreeMap<String, String>,
    external: Vec<String>,
    #[serde(skip_serializing)]
    cases: Vec<Scenario>,
    /// Why there are none.
    no_cases: Option<String>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    kind: String,
    shows: Vec<String>,
    refuses: Vec<String>,
}

#[derive(Serialize, Default)]
struct Feature {
    sources: BTreeSet<&'static str>,
    description: Option<String>,
    operations: Vec<String>,
    commands: Vec<String>,
    /// Where the source names a behavior that no command, operation or capability stands for.
    anchor: Option<scan::Anchor>,
}

impl Feature {
    fn related(&self, key: &str, link: impl Fn(&str) -> String) -> Vec<String> {
        let mut lines = Vec::new();
        for (label, names) in [("Calls", &self.operations), ("Used by", &self.commands)] {
            // A command and its operation can already share a row.
            let others = names.iter().map(String::as_str).filter(|name| *name != key);
            let links: Vec<_> = others.map(&link).collect();
            if !links.is_empty() {
                lines.push(format!("{label} {}", links.join(", ")));
            }
        }
        lines
    }
}

impl Cmd {
    fn link(self, features: &mut BTreeMap<String, Feature>) -> Result<()> {
        let Self {
            path,
            about,
            operations,
        } = self;
        for id in &operations {
            let operation = features
                .get_mut(id)
                .filter(|f| f.sources.contains("api"))
                .with_context(|| format!("{path} names an unknown public operation {id}"))?;
            operation.sources.insert("cli");
            operation.commands.push(path.clone());
        }
        let command = features.entry(path).or_default();
        command.sources.insert("cli");
        command.description.get_or_insert(about);
        command.operations = operations;
        Ok(())
    }
}

/// Adds the behaviors that only their source names.
fn name(features: &mut BTreeMap<String, Feature>, keys: Vec<(String, scan::Anchor)>) -> Result<()> {
    for (key, mut anchor) in keys {
        if let Some(other) = features.get(&key) {
            let other = other.anchor.as_ref().map(|other| other.place.as_str());
            // The same file can be part of several crates.
            ensure!(
                other == Some(&anchor.place),
                "{}: {key} already names what {} declares",
                anchor.place,
                other.unwrap_or("another source")
            );
            continue;
        }
        let feature = Feature {
            sources: ["named"].into(),
            description: anchor.description.take(),
            anchor: Some(anchor),
            ..Feature::default()
        };
        features.insert(key, feature);
    }
    Ok(())
}

const MATRIX: &str = "crates/tests/conformance/catalogue.json";

fn targets(root: &Path) -> Result<Vec<Target>> {
    let Matrix { mut targets } = serde_json::from_slice(&fs::read(root.join(MATRIX))?)?;
    // NixOS replaces KVM with TCG for one-vCPU guests. The emulator has no Roost offer.
    targets.push(Target {
        id: "tcg-x86_64".into(),
        backend: "qemu".into(),
        accelerator: Some("tcg".into()),
        arch: "x86_64".into(),
        execution: Execution::Emulation,
        host_os: Some("linux".into()),
        bench_os: None,
        offers: BTreeMap::new(),
        external: vec![],
        cases: vec![],
        no_cases: Some("only NixOS tests run in the emulator".into()),
    });
    Ok(targets)
}

struct Catalogue {
    features: BTreeMap<String, Feature>,
    targets: Vec<Target>,
    tests: scan::Links,
}

impl Catalogue {
    fn read(root: &Path) -> Result<Self> {
        let mut features = BTreeMap::<String, Feature>::new();
        let mut add = |key: &str, source, doc: Option<&str>| {
            let feature = features.entry(key.to_owned()).or_default();
            feature.sources.insert(source);
            if feature.description.is_none() {
                feature.description = doc.map(str::to_owned);
            }
        };
        for cap in Cap::ALL {
            add(cap.key(), "backend", Some(cap.meta().doc));
        }
        for cap in StorageCapability::ALL {
            add(cap.key(), "pool", None);
        }
        for op in OPS.iter().filter(|op| op.auth != AuthKind::Node) {
            add(op.id, "api", Some(op.summary));
        }
        let Commands { commands } =
            serde_json::from_slice(&fs::read(root.join("crates/bin/roost/commands.json"))?)?;
        for command in commands {
            command.link(&mut features)?;
        }
        let mut tests = scan::Links::read(root)?;
        name(&mut features, std::mem::take(&mut tests.keys))?;
        let mut targets = targets(root)?;
        for target in &mut targets {
            for scenario in target.cases.drain(..) {
                tests.cases.push(Case {
                    target: target.id.clone(),
                    kind: scenario.kind,
                    suite: target.backend.clone(),
                    name: scenario.name,
                    shows: scenario.shows,
                    refuses: scenario.refuses,
                    place: MATRIX.into(),
                    ..Case::default()
                });
            }
        }
        tests.cases.sort();
        let catalogue = Self {
            features,
            targets,
            tests,
        };
        catalogue.validate()?;
        Ok(catalogue)
    }

    fn validate(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        for target in &self.targets {
            ensure!(ids.insert(&target.id), "duplicate target {}", target.id);
            let host = target.host_os.as_deref();
            if target.execution == Execution::Simulation {
                ensure!(
                    host.is_none(),
                    "{} is a simulation and cannot have a host_os",
                    target.id
                );
            } else {
                ensure!(
                    host.is_some_and(|os| run::HOSTS.contains(&(os, target.arch.as_str()))),
                    "{} needs a host_os that runs on {}",
                    target.id,
                    target.arch
                );
            }
            let has_cases = self
                .tests
                .cases
                .iter()
                .any(|c| c.target == target.id && c.suite == target.backend);
            ensure!(
                has_cases == target.bench_os.is_some() && has_cases != target.no_cases.is_some(),
                "{} needs either conformance cases and their host or the reason why there are none",
                target.id
            );
            if target.execution == Execution::Emulation {
                continue;
            }
            for cap in Cap::ALL {
                ensure!(
                    target.offers.contains_key(cap.key()),
                    "{} missing {cap}, run `just schema`",
                    target.id
                );
            }
        }
        let mut names = BTreeSet::new();
        for case in &self.tests.cases {
            // A report could not tell them apart.
            ensure!(
                names.insert((
                    (&case.target, &case.condition),
                    (&case.kind, &case.suite, &case.binary),
                    (&case.variant, &case.needs_host_arch, &case.needs_env),
                    &case.name
                )),
                "{}: another test of {} is {} as well",
                case.place,
                case.suite,
                case.name
            );
            ensure!(
                matches!(
                    case.kind.as_str(),
                    "contract"
                        | "negative"
                        | "refusal"
                        | "scenario"
                        | "proxy"
                        | "package"
                        | "test"
                        | "linux-test"
                        | "macos-test"
                        | "e2e"
                        | "nix"
                ),
                "unknown test kind {}",
                case.kind
            );
            let endpoints: Vec<_> = case.target.split('>').collect();
            ensure!(
                case.target == "any"
                    || (endpoints.len() <= 2
                        && endpoints
                            .iter()
                            .all(|id| self.targets.iter().any(|t| t.id == *id))),
                "{}: {} names the unknown target {}",
                case.place,
                case.name,
                case.target
            );
            if case.binary.is_some() {
                let mut runnable = false;
                for (os, arch) in run::HOSTS {
                    if run::obstacle(case, &self.targets, os, arch)?.is_none() {
                        runnable = true;
                        break;
                    }
                }
                ensure!(
                    runnable,
                    "{}: no host can run {} on {}",
                    case.place,
                    case.name,
                    case.target
                );
            }
            for key in case.shows.iter().chain(&case.refuses) {
                ensure!(
                    self.features.contains_key(key),
                    "{}: {} names the unknown feature {key}",
                    case.place,
                    case.name
                );
            }
            ensure!(
                (case.condition == "physical") == (case.suite == "physical"),
                "{} invalid physical host selection",
                case.name
            );
            ensure!(
                case.kind != "nix" || case.condition != "conditional",
                "{} Nix reports identify builds, not individual branches",
                case.name
            );
        }
        Ok(())
    }

    fn select(&self, opts: &Options) -> Result<Selection<'_>> {
        let targets: Vec<_> = self
            .targets
            .iter()
            .filter(|t| {
                opts.backend
                    .as_ref()
                    .is_none_or(|b| *b == t.backend || t.accelerator.as_ref() == Some(b))
                    && opts
                        .target
                        .as_ref()
                        .is_none_or(|id| id.split('>').any(|endpoint| endpoint == t.id))
            })
            .collect();
        ensure!(
            !targets.is_empty()
                || (opts.target.as_deref() == Some("any") && opts.backend.is_none()),
            "unknown target or backend"
        );
        let mut features: BTreeMap<_, _> = self
            .features
            .iter()
            .filter(|(k, _)| {
                opts.feature.as_ref().is_none_or(|prefix| {
                    *k == prefix
                        || k.strip_prefix(prefix)
                            .is_some_and(|suffix| suffix.starts_with('.'))
                })
            })
            .map(|(k, f)| (k.as_str(), f))
            .collect();
        ensure!(!features.is_empty(), "unknown feature");
        let cases: Vec<_> = self
            .tests
            .cases
            .iter()
            .filter(|case| {
                opts.test.as_ref().is_none_or(|name| *name == case.name)
                    && opts.target.as_ref().is_none_or(|id| *id == case.target)
                    && (opts.backend.is_none()
                        || case
                            .target
                            .split('>')
                            .any(|id| targets.iter().any(|t| id == t.id)))
                    && opts
                        .env
                        .as_ref()
                        .is_none_or(|env| env == case.environment())
                    && (!opts.run || opts.env.is_some() || case.environment() != "physical")
                    && case
                        .shows
                        .iter()
                        .chain(&case.refuses)
                        .any(|k| features.contains_key(k.as_str()))
            })
            .collect();
        ensure!(opts.test.is_none() || !cases.is_empty(), "no matching test");
        if let Some(id) = &opts.target {
            ensure!(
                id == "any"
                    || targets.iter().any(|t| *id == t.id)
                    || self.tests.cases.iter().any(|c| c.target == *id),
                "unknown route {id}"
            );
        }
        if opts.test.is_some() {
            features.retain(|key, _| cases.iter().any(|c| c.covers(key)));
        }
        if opts.missing_tests {
            features.retain(|key, _| !cases.iter().any(|c| c.behavior(key)));
        }
        let tests = cases
            .into_iter()
            .filter(|c| features.keys().any(|key| c.covers(key)))
            .map(|case| Test::new(case, &self.targets))
            .collect::<Result<_>>()?;
        Ok(Selection {
            targets,
            features,
            tests,
            results: vec![],
            stale: vec![],
            unmapped: &self.tests.unmapped,
        })
    }
}

#[derive(Serialize)]
struct Test<'a> {
    #[serde(flatten)]
    case: &'a Case,
    file: &'a str,
    command: String,
    environment: &'static str,
    mode: &'static str,
}

impl<'a> Test<'a> {
    fn new(case: &'a Case, targets: &[Target]) -> Result<Self> {
        Ok(Self {
            case,
            file: case.file(),
            command: run::command(case),
            environment: case.environment(),
            mode: run::mode(case, targets)?,
        })
    }
}

#[derive(Serialize, Default)]
struct Selection<'a> {
    targets: Vec<&'a Target>,
    features: BTreeMap<&'a str, &'a Feature>,
    tests: Vec<Test<'a>>,
    results: Vec<run::Outcome>,
    stale: Vec<String>,
    unmapped: &'a [String],
}

impl Selection<'_> {
    fn observe(&mut self, catalogue: &Catalogue, mut row: run::Outcome) -> Result<()> {
        if !catalogue.tests.cases.iter().any(|c| c.matches(&row.case))
            || row.mode != run::mode(&row.case, &catalogue.targets)?
        {
            self.stale.push(format!(
                "{} {}::{} at {}",
                row.case.target, row.case.suite, row.case.name, row.revision
            ));
        } else if self.tests.iter().any(|t| t.case.matches(&row.case)) {
            run::validate(&row, &catalogue.targets)?;
            self.narrow(&mut row);
            self.results.push(row);
        }
        Ok(())
    }

    fn narrow(&self, row: &mut run::Outcome) {
        if row.status == "passed" && !self.features.keys().any(|k| row.case.covers(k)) {
            row.status = "skipped".into();
            row.reason = Some("no selected behavior available on this host".into());
        }
    }

    fn print(&self, detailed: bool) {
        println!(
            "{:<30} {:<16} {:>5} {:>7}  Offers by configuration",
            "Feature", "Source", "Tests", "Refuses"
        );
        for (key, feature) in &self.features {
            let tests: Vec<_> = self.tests.iter().filter(|t| t.case.covers(key)).collect();
            let offers = self
                .targets
                .iter()
                .filter_map(|t| t.offers.get(*key).map(|v| format!("{}={v}", t.id)))
                .collect::<Vec<_>>();
            let (shows, refuses) = counts(key, tests.iter().map(|test| test.case));
            println!(
                "{key:<30} {:<16} {shows:>5} {refuses:>7}  {}",
                feature
                    .sources
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
                    .join(","),
                if offers.is_empty() {
                    "—".into()
                } else {
                    offers.join(" ")
                }
            );
            if detailed {
                if let Some(description) = &feature.description {
                    println!("  {description}");
                }
                if let Some(anchor) = &feature.anchor {
                    println!("  Defined at {}", anchor.place);
                }
                for line in feature.related(key, str::to_owned) {
                    println!("  {line}");
                }
                for test in tests {
                    let case = test.case;
                    let claim = match (case.supports(key), case.refuses.iter().any(|k| k == key)) {
                        _ if case.kind == "contract" => "checks contract",
                        (true, true) => "checks success and refusal",
                        (true, false) => "checks success",
                        _ => "checks refusal",
                    };
                    let condition = if case.condition.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", case.condition)
                    };
                    println!(
                        "  {} {} {claim}{condition}   {}",
                        case.target, case.kind, test.command
                    );
                }
            }
        }
        for row in &self.results {
            let mut claims = Vec::new();
            if !row.case.shows.is_empty() {
                claims.push(format!("shows {}", row.case.shows.join(", ")));
            }
            if !row.case.refuses.is_empty() {
                claims.push(format!("refuses {}", row.case.refuses.join(", ")));
            }
            println!(
                "{} {} {}::{}  {}  {}ms  {}{}  {} {}",
                row.case.target,
                row.mode,
                row.case.suite,
                row.case.name,
                row.status,
                row.duration_ms,
                row.revision,
                if row.prebuilt { " (prebuilt)" } else { "" },
                claims.join(" / "),
                row.reason.as_deref().unwrap_or("")
            );
        }
        for stale in &self.stale {
            eprintln!("Excluded stale result for {stale}");
        }
        if !self.unmapped.is_empty() {
            eprintln!("{} tests have no feature links", self.unmapped.len());
        }
    }
}

/// A replacement test keeps coverage even when its name, suite or implementation changes.
fn coverage(cases: &[Case]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for case in cases.iter().filter(|case| case.behavioral()) {
        let mut target = case.target.clone();
        if !case.condition.is_empty() {
            target += &format!(" when {}", case.condition);
        } else if case.kind == "nix" {
            target += " when virtual";
        }
        for (claim, keys) in [("shows", &case.shows), ("refuses", &case.refuses)] {
            found.extend(keys.iter().map(|key| format!("{claim} {key} on {target}")));
        }
    }
    found
}

pub(super) fn index(root: &Path, check: bool) -> Result<()> {
    let catalogue = Catalogue::read(root)?;
    let index = json!({
        "features": catalogue.features.keys().collect::<Vec<_>>(),
        "inputs": inputs::read(root)?,
        "coverage": coverage(&catalogue.tests.cases),
    });
    for (name, text) in [
        ("docs/feature-index.json", format!("{index:#}\n")),
        ("docs/feature-index.md", reference::markdown(&catalogue)),
    ] {
        let file = root.join(name);
        if check {
            ensure!(
                fs::read_to_string(file)? == text,
                "{name} is out of date; run `just schema`"
            );
        } else {
            roost_forms::write(&file, &text)?;
        }
    }
    Ok(())
}

pub(super) fn catalogue(root: &Path, opts: Options) -> Result<()> {
    let catalogue = Catalogue::read(root)?;
    if let Some(path) = &opts.compiled {
        let compiled = serde_json::from_slice(&fs::read(path)?);
        catalogue
            .tests
            .compare(&compiled.context("not a list of tests")?)?;
    }
    let mut selection = catalogue.select(&opts)?;
    let failed = if opts.run {
        let (results, failed) = run::execute(
            root,
            &catalogue.targets,
            &selection,
            opts.report.as_deref().context("--report is required")?,
        )?;
        selection.results = results;
        failed
    } else {
        false
    };
    for path in &opts.results {
        for row in run::load(path).with_context(|| path.display().to_string())? {
            selection.observe(&catalogue, row)?;
        }
    }
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&selection)?);
    } else {
        selection.print(opts.feature.is_some() || opts.test.is_some());
        if opts.target.is_some() || opts.backend.is_some() {
            for target in &selection.targets {
                if let Some(why) = &target.no_cases {
                    println!("{} has no conformance cases because {why}", target.id);
                }
            }
        }
    }
    ensure!(
        !failed,
        "some tests failed or did not run, see the execution report"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;

    #[test]
    fn retirement_checks_the_last_claim_for_each_target_and_environment() {
        let case = Case {
            target: "hvf-arm64".into(),
            kind: "test".into(),
            shows: vec!["vm.create".into()],
            refuses: vec!["vm.create".into()],
            ..Case::default()
        };

        let mut other = case.clone();
        other.target = "vz-arm64".into();
        other.condition = "physical".into();
        let expected = BTreeSet::from([
            "shows vm.create on hvf-arm64".into(),
            "refuses vm.create on hvf-arm64".into(),
            "shows vm.create on vz-arm64 when physical".into(),
            "refuses vm.create on vz-arm64 when physical".into(),
        ]);
        assert_eq!(coverage(&[case.clone(), case.clone(), other]), expected);
        let mut conditional = case.clone();
        conditional.condition = "conditional".into();
        let mut contract = case;
        contract.kind = "contract".into();
        assert!(coverage(&[conditional, contract]).is_empty());
    }

    #[test]
    fn stale_and_unavailable_claims_cannot_pass_a_filtered_query() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let catalogue = Catalogue::read(&root)?;
        let mut selection = catalogue.select(&Options {
            feature: Some("cpu.models".into()),
            target: Some("kvm-x86_64".into()),
            test: Some("no_field_of_a_spec_is_ignored".into()),
            ..Options::default()
        })?;
        let case = selection.tests[0].case;
        let row = |case| run::Outcome {
            case,
            status: "passed".into(),
            reason: None,
            duration_ms: 1,
            mode: "contract".into(),
            revision: "test".into(),
            prebuilt: false,
            host_os: "linux".into(),
            host_arch: "x86_64".into(),
            started_at: 1,
        };
        let mut old = case.clone();
        old.name = "removed".into();
        selection.observe(&catalogue, row(old))?;
        let mut old_mode = row(case.clone());
        old_mode.mode = "guest".into();
        selection.observe(&catalogue, old_mode)?;
        let mut limited = case.clone();
        limited.shows.retain(|key| key != "cpu.models");
        assert!(!limited.shows.is_empty());
        selection.observe(&catalogue, row(limited))?;
        selection.observe(&catalogue, row(case.clone()))?;
        assert_eq!(selection.stale.len(), 2);
        assert_eq!(selection.results.len(), 2);
        assert_eq!(selection.results[0].status, "skipped");
        assert_eq!(selection.results[1].status, "passed");
        Ok(())
    }

    #[test]
    fn old_fixture_requirements_are_still_readable() -> Result<()> {
        let mut case = serde_json::to_value(Case::default())?;
        case["needs_env"] = json!("ROOST_FIXTURE");
        assert_eq!(
            serde_json::from_value::<Case>(case.clone())?.needs_env,
            ["ROOST_FIXTURE"]
        );
        case["needs_env"] = json!(null);
        assert!(serde_json::from_value::<Case>(case)?.needs_env.is_empty());
        Ok(())
    }

    #[test]
    fn an_older_report_counts_only_if_its_suite_is_one_binary() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let catalogue = Catalogue::read(&root)?;
        for (kind, counts) in [
            ("test", false),
            ("package", false),
            ("proxy", false),
            ("e2e", true),
            ("scenario", true),
            ("nix", true),
        ] {
            let mut cases = catalogue.tests.cases.iter();
            let case = cases.find(|case| case.kind == kind).context(kind)?;
            let mut row = serde_json::to_value(run::Outcome {
                case: case.clone(),
                status: "failed".into(),
                reason: None,
                duration_ms: 1,
                mode: run::mode(case, &catalogue.targets)?.into(),
                revision: "test".into(),
                prebuilt: false,
                host_os: "linux".into(),
                host_arch: "x86_64".into(),
                started_at: 1,
            })?;
            let fields = row["case"].as_object_mut().context("no case")?;
            for field in ["binary", "needs_host_arch", "needs_env"] {
                fields.remove(field).context(field)?;
            }
            let file = tempfile::NamedTempFile::new()?;
            serde_json::to_writer(&file, &json!({ "results": [row] }))?;
            let mut selection = catalogue.select(&Options::default())?;
            for row in run::load(file.path())? {
                let mut gated = case.clone();
                gated.needs_host_arch = Some("aarch64".into());
                assert!(!gated.matches(&row.case), "{kind}");
                selection.observe(&catalogue, row)?;
            }
            assert_eq!(selection.results.len(), usize::from(counts), "{kind}");
            assert_eq!(selection.stale.len(), usize::from(!counts), "{kind}");
        }
        Ok(())
    }

    #[test]
    fn a_claim_needs_a_host_that_can_run_it() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut catalogue = Catalogue::read(&root)?;
        let mut cases = catalogue.tests.cases.iter();
        let is_plain = |case: &&Case| case.kind == "test" && case.needs_host_arch.is_none();
        let plain = cases.find(is_plain).context("no plain test")?.clone();
        let mut check = |claims: &[(&str, &str, &str)]| {
            catalogue.tests.cases.retain(|case| case.place != "a.rs:1");
            catalogue
                .tests
                .cases
                .extend(claims.iter().map(|(kind, target, arch)| Case {
                    kind: (*kind).into(),
                    target: (*target).into(),
                    needs_host_arch: Some((*arch).into()),
                    place: "a.rs:1".into(),
                    ..plain.clone()
                }));
            catalogue.validate().map_err(|error| error.to_string())
        };
        // The two are different tests, although their names are the same.
        let both = [("test", "any", "aarch64"), ("test", "any", "x86_64")];
        assert_eq!(check(&both), Ok(()));
        assert_eq!(check(&[("macos-test", "any", "aarch64")]), Ok(()));
        for impossible in [
            ("macos-test", "any", "x86_64"),
            ("linux-test", "kvm-arm64", "x86_64"),
        ] {
            let error = check(&[impossible]).unwrap_err();
            assert!(error.contains("a.rs:1: no host can run"), "{error}");
        }
        let twice = [("test", "any", "aarch64"); 2];
        assert!(check(&twice).unwrap_err().contains("another test of"));
        Ok(())
    }

    #[test]
    fn a_claim_needs_a_key_and_a_key_one_meaning() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut catalogue = Catalogue::read(&root)?;
        let anchor = catalogue
            .features
            .remove("agent.exec")
            .and_then(|feature| feature.anchor)
            .context("agent.exec has no anchor")?;
        let omitted = catalogue.validate().unwrap_err().to_string();
        let (place, error) = omitted.split_once(": ").context("no place")?;
        let (file, line) = place.split_once(':').context("no line")?;
        assert!(root.join(file).is_file() && line.parse::<usize>()? > 1);
        assert!(error.ends_with("names the unknown feature agent.exec"));

        let mut declare = |key: &str, place: &str| {
            let mut anchor = anchor.clone();
            anchor.place = place.into();
            name(&mut catalogue.features, vec![(key.into(), anchor)]).map_err(|e| e.to_string())
        };
        assert_eq!(declare("vm.late", "a.rs:1"), Ok(()));
        assert_eq!(declare("vm.late", "a.rs:1"), Ok(()));
        let twice = "b.nix:2: vm.late already names what a.rs:1 declares";
        assert_eq!(declare("vm.late", "b.nix:2"), Err(twice.into()));
        let taken = "a.rs:2: vm.move already names what another source declares";
        assert_eq!(declare("vm.move", "a.rs:2"), Err(taken.into()));
        Ok(())
    }

    #[test]
    fn a_target_has_conformance_cases_or_says_why_not() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (id, reason) in [("kvm-arm64", None), ("kvm-x86_64", Some("a reason"))] {
            let mut catalogue = Catalogue::read(&root)?;
            let mut targets = catalogue.targets.iter_mut();
            let target = targets.find(|t| t.id == id).context(id)?;
            target.no_cases = reason.map(str::to_owned);
            let error = catalogue.validate().unwrap_err().to_string();
            assert!(error.contains(id), "{error}");
        }
        Ok(())
    }

    #[test]
    fn only_a_simulation_has_no_host() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut catalogue = Catalogue::read(&root)?;
        let needed = "needs a host_os that runs on x86_64";
        let simulated = "is a simulation and cannot have a host_os";
        for (id, host, reason) in [
            ("kvm-x86_64", None, needed),
            ("tcg-x86_64", None, needed),
            ("kvm-x86_64", Some("macos"), needed),
            ("fake-x86_64", Some("linux"), simulated),
        ] {
            let mut targets = catalogue.targets.iter();
            let index = targets.position(|t| t.id == id).context(id)?;
            let host = host.map(str::to_owned);
            let known = std::mem::replace(&mut catalogue.targets[index].host_os, host);
            let error = catalogue.validate().unwrap_err().to_string();
            assert_eq!(error, format!("{id} {reason}"));
            catalogue.targets[index].host_os = known;
        }
        catalogue.validate()
    }

    #[test]
    fn schemas_and_feature_index_are_current() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        // The inputs come from these files, so a new one is missing until they are written.
        schema::check(&root, &schema::generated()?)?;
        index(&root, true)
    }

    #[test]
    fn repository_links_are_complete_and_queries_keep_claims_separate() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut catalogue = Catalogue::read(&root)?;
        assert!(
            catalogue.tests.unmapped.is_empty(),
            "missing feature links for {:?}",
            catalogue.tests.unmapped
        );
        for target in &catalogue.targets {
            if target.execution != Execution::Simulation {
                for key in &target.external {
                    assert!(
                        catalogue
                            .tests
                            .cases
                            .iter()
                            .any(|c| c.kind == "e2e" && c.target == target.id && c.supports(key)),
                        "{} lacks external evidence for {key}",
                        target.id
                    );
                }
            }
        }

        let opts = Options {
            feature: Some("vm.snapshot".into()),
            backend: Some("qemu".into()),
            ..Options::default()
        };
        let selection = catalogue.select(&opts)?;
        assert_eq!(selection.features.len(), 4);
        for target in ["kvm-x86_64", "hvf-arm64"] {
            assert!(
                selection
                    .tests
                    .iter()
                    .any(|t| t.case.target == target && t.case.supports("vm.snapshot.restore"))
            );
        }
        assert!(selection.tests.iter().all(|t| t.case.target != "vz-arm64"));
        assert!(selection.results.is_empty());

        let conditional = Options {
            feature: Some("cpu.nested".into()),
            target: Some("vz-arm64".into()),
            missing_tests: true,
            ..Options::default()
        };
        assert!(
            catalogue
                .select(&conditional)?
                .features
                .contains_key("cpu.nested")
        );
        let emulated = Options {
            target: Some("tcg-x86_64>tcg-x86_64".into()),
            feature: Some("vm.move".into()),
            ..Options::default()
        };
        let rows = catalogue.select(&emulated)?;
        assert_eq!(rows.tests.len(), 1);
        assert_eq!(rows.tests[0].environment, "virtual");
        assert!(rows.targets[0].offers.is_empty());
        let unsupported = Options {
            feature: Some("lifecycle.reset".into()),
            backend: Some("vz".into()),
            missing_tests: true,
            ..Options::default()
        };
        let selection = catalogue.select(&unsupported)?;
        assert!(selection.features.contains_key("lifecycle.reset"));
        assert!(
            selection
                .tests
                .iter()
                .any(|t| t.case.refuses.iter().any(|r| r == "lifecycle.reset"))
        );
        let mut opts = Options {
            feature: Some("vm.move.preflight".into()),
            run: true,
            ..Options::default()
        };
        assert!(
            catalogue
                .select(&opts)?
                .tests
                .iter()
                .all(|t| t.environment != "physical")
        );
        opts.env = Some("physical".into());
        let physical = catalogue.select(&opts)?;
        assert_eq!(physical.tests.len(), 1);
        assert_eq!(physical.tests[0].case.name, "preflight");
        for invalid in [
            Options {
                feature: Some("typo".into()),
                ..Options::default()
            },
            Options {
                target: Some("kvm-x86_64>typo".into()),
                ..Options::default()
            },
            Options {
                backend: Some("typo".into()),
                ..Options::default()
            },
            Options {
                test: Some("typo".into()),
                ..Options::default()
            },
        ] {
            assert!(catalogue.select(&invalid).is_err());
        }

        let case = &catalogue.tests.cases[0];
        let mut unrelated = case.clone();
        unrelated.shows.push("unknown".into());
        assert!(!case.matches(&unrelated));
        catalogue.tests.cases[0] = unrelated;
        assert!(catalogue.validate().is_err());
        Ok(())
    }
}
