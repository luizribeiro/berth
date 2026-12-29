//! Finds what the sources say about features: which tests show one, and which items name one.

mod module;
mod nix;
mod rust;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Case;

/// A Cargo target. Each has a test binary of its own.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Binary {
    pub package: String,
    pub kind: Kind,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
    /// Also a procedural macro.
    Lib,
    Bin,
    Test,
    Example,
    Bench,
}

impl Binary {
    /// What nextest calls it.
    pub(super) fn id(&self) -> String {
        let Self {
            package,
            kind,
            name,
        } = self;
        match kind {
            Kind::Lib => package.clone(),
            Kind::Bin => format!("{package}::bin/{name}"),
            Kind::Test => format!("{package}::{name}"),
            Kind::Example => format!("{package}::example/{name}"),
            Kind::Bench => format!("{package}::bench/{name}"),
        }
    }

    /// What selects it in its package.
    pub(super) fn args(&self) -> Vec<&str> {
        let flag = match self.kind {
            Kind::Lib => return vec!["--lib"],
            Kind::Bin => "--bin",
            Kind::Test => "--test",
            Kind::Example => "--example",
            Kind::Bench => "--bench",
        };
        vec![flag, &self.name]
    }
}

/// Where a behavior has its name.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Anchor {
    /// The file and line, for errors.
    #[serde(skip)]
    pub place: String,
    pub(super) file: PathBuf,
    /// Nothing for a whole Nix file.
    pub(super) item: Option<String>,
    /// The first sentence about it.
    #[serde(skip)]
    pub description: Option<String>,
}

#[derive(Default)]
pub(super) struct Links {
    pub cases: Vec<Case>,
    /// Ignored tests and NixOS tests that do not say what they show.
    pub unmapped: Vec<String>,
    /// The binary and the name of all ignored tests, also of those that only another test starts.
    ignored: BTreeSet<(String, String)>,
    pub keys: Vec<(String, Anchor)>,
    /// What Cargo compiles.
    files: BTreeSet<PathBuf>,
}

impl Links {
    pub(super) fn read(root: &Path) -> Result<Self> {
        let mut links = rust::read(root)?;
        nix::read(root, &mut links)?;
        links.unmapped.sort();
        Ok(links)
    }

    /// The runner selects tests by the names that the scan derives. `compiled` has those of a build
    /// for Linux with the default features, from `cargo nextest list --run-ignored all
    /// --message-format json`.
    pub(super) fn compare(&self, compiled: &Value) -> Result<()> {
        let mut names = BTreeSet::new();
        let binaries = compiled["rust-suites"].as_object();
        for (id, binary) in binaries.context("not a list of tests")? {
            for (name, test) in binary["testcases"].as_object().into_iter().flatten() {
                let is_slow = test["ignored"] == true;
                ensure!(
                    !is_slow || self.ignored.contains(&(id.clone(), name.clone())),
                    "the scan does not see the ignored test {name} of {}",
                    binary["binary-name"].as_str().unwrap_or(id)
                );
                names.insert((id.clone(), name, is_slow));
            }
        }
        let arch = compiled_arch(compiled);
        for case in self.cases.iter().filter(|case| !case.is_macos) {
            let is_slow = match case.kind.as_str() {
                "e2e" | "package" => true,
                "test" | "linux-test" => false,
                _ => continue,
            };
            // Workspace feature unification can hide a test that a package-only build includes.
            if !case.variant.is_empty() || !case.without_features.is_empty() {
                continue;
            }
            let Case { place, name, .. } = case;
            if let Some(needed) = &case.needs_host_arch {
                let arch = arch.with_context(|| {
                    format!("{place}: {name} needs {needed}, but the list does not name a platform")
                })?;
                if arch != needed {
                    continue;
                }
            }
            let id = case.binary.as_ref().map(Binary::id).unwrap_or_default();
            ensure!(
                names.contains(&(id.clone(), name, is_slow)),
                "{place}: {id} has no test {name}"
            );
        }
        Ok(())
    }
}

/// The architecture that a list of tests is for.
fn compiled_arch(compiled: &Value) -> Option<&str> {
    let build = &compiled["rust-build-meta"];
    // Only a cross build has a target that is not the host.
    let platforms = [
        &build["platforms"]["targets"][0]["platform"],
        &build["target-platforms"][0],
        &build["platforms"]["host"]["platform"],
    ];
    let triple = platforms.iter().find_map(|p| p["triple"].as_str())?;
    triple.split('-').next()
}

fn claims(base: &Case, text: &str) -> Result<Vec<Case>> {
    let mut cases = BTreeMap::new();
    for clause in text.split(';') {
        let (action, rest) = clause
            .trim()
            .split_once(' ')
            .context("expected shows or refuses")?;
        ensure!(
            matches!(action, "shows" | "refuses"),
            "invalid action {action}"
        );
        let (keys, rest) = rest.split_once(" on ").context("expected 'on <target>'")?;
        let (targets, condition) = rest.split_once(" when ").unwrap_or((rest, ""));
        ensure!(
            matches!(
                condition,
                "" | "old-proxy"
                    | "conditional"
                    | "physical"
                    | "legacy-plan"
                    | "host-only"
                    | "xorriso"
                    | "roost-bundle"
                    | "wasmi-image-worker"
                    | "direct-qemu"
            ),
            "unknown condition {condition}"
        );
        ensure!(
            !keys.trim().is_empty() && !targets.trim().is_empty(),
            "empty keys or targets"
        );
        for target in targets.split_whitespace() {
            let case = cases.entry((target, condition)).or_insert_with(|| Case {
                target: target.into(),
                condition: condition.into(),
                ..base.clone()
            });
            let list = if action == "shows" {
                &mut case.shows
            } else {
                &mut case.refuses
            };
            for key in keys.split_whitespace() {
                ensure!(!list.iter().any(|k| k == key), "duplicate {action} {key}");
                list.push(key.into());
            }
        }
    }
    Ok(cases.into_values().collect())
}

fn is_claim(clause: &str) -> bool {
    let clause = clause.trim_start();
    clause.starts_with("shows ") || clause.starts_with("refuses ")
}

/// Whether somebody could take a line for a link, also if it has a mistake.
fn resembles_link(line: &str) -> bool {
    // Few lines of the sources get past this.
    if !["how", "efuse", "eature "]
        .iter()
        .any(|part| line.contains(part))
    {
        return false;
    }
    let line = line.to_lowercase();
    let words = line.split(|c: char| c.is_whitespace() || ",;*/".contains(c));
    let words = words.map(|word| word.trim_end_matches('.'));
    let words = words.filter(|word| !word.is_empty());
    let words = Vec::from_iter(words);
    let is_named = |word: &str| word.strip_suffix(':').is_some_and(is_key);
    if words
        .windows(2)
        .any(|pair| pair[0] == "feature" && is_named(pair[1]))
    {
        return true;
    }
    let verb = |word: &&str| ["show", "shows", "refuse", "refuses"].contains(word);
    let words = words.into_iter().skip_while(|word| !verb(word));
    let words = Vec::from_iter(words.skip(1));
    let is_target =
        |word: &str| word == "any" || word.ends_with("-arm64") || word.ends_with("-x86_64");
    let has_key = words.first().is_some_and(|word| word.contains('.'));
    let mut pairs = words.windows(2);
    pairs.any(|pair| is_target(pair[1]) && (has_key || pair[0] == "on"))
}

const STRAY: &str = "this reads like a link, but does not count, see docs/testing.md";

/// The lines that somebody could take for a link or a part of one, while `links` does not have
/// them. Only another link can follow one in a comment that begins with `start`.
fn strays(text: &str, start: &str, links: &BTreeSet<usize>) -> Vec<usize> {
    let mut found = Vec::new();
    let mut is_after = false;
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let is_similar = resembles_link(line);
        let comment = line.trim_start().strip_prefix(start);
        let goes_on = is_after && comment.is_some_and(|text| !text.trim().is_empty());
        if (is_similar || goes_on) && !links.contains(&line_number) {
            found.push(line_number);
        }
        is_after = is_similar && comment.is_some();
    }
    found
}

/// Only these aliases are feature keys. The others are for readers of the documentation.
fn is_key(text: &str) -> bool {
    let known = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    let mut parts = text.split('.');
    text.contains('.') && parts.all(|part| !part.is_empty() && part.chars().all(known))
}

/// The files of a kind, relative to `root`.
fn files(root: &Path, dir: impl AsRef<Path>, kind: &str) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    for entry in fs::read_dir(root.join(&dir))? {
        let entry = entry?;
        let path = dir.as_ref().join(entry.file_name());
        if entry.file_type()?.is_dir() {
            found.extend(files(root, path, kind)?);
        } else if path.extension().is_some_and(|ext| ext == kind) {
            found.insert(path);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn distinguish_refusals_targets_and_conditions() -> Result<()> {
        let cases = claims(
            &Case::default(),
            "shows vm.start vm.stop on a b; refuses vm.start on a; shows vm.pause on b when conditional",
        )?;
        assert_eq!(cases.len(), 3);
        assert_eq!(cases[0].refuses, ["vm.start"]);
        assert_eq!(cases[1].shows, ["vm.start", "vm.stop"]);
        assert!(cases[1].refuses.is_empty());
        assert_eq!(cases[2].condition, "conditional");
        for bad in [
            "show vm.start on a",
            "shows vm.start",
            "shows a a on b",
            "shows x on a when typo",
        ] {
            assert!(claims(&Case::default(), bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_test_has_the_name_that_cargo_gives_it() -> Result<()> {
        let list = r#"{"rust-suites": {
            "roost-e2e::disk": {
                "package-name": "roost-e2e",
                "binary-name": "disk",
                "testcases": {"moves::back": {"kind": "test", "ignored": true}}
            },
            "roost-types": {
                "package-name": "roost-types",
                "binary-name": "roost_types",
                "testcases": {"tests::parses": {"kind": "test", "ignored": false}}
            }
        }}"#;
        let compiled = serde_json::from_str(list)?;
        let ignored = BTreeSet::from([("roost-e2e::disk".to_owned(), "moves::back".to_owned())]);
        let has = |kind: &str, suite: &str, name: &str, variant: &str| {
            let binary = if kind == "e2e" {
                binary("roost-e2e", Kind::Test, suite)
            } else {
                binary(suite, Kind::Lib, suite)
            };
            let case = Case {
                kind: kind.into(),
                suite: suite.into(),
                name: name.into(),
                variant: variant.into(),
                binary: Some(binary),
                is_macos: suite == "macos",
                ..Case::default()
            };
            let links = Links {
                cases: vec![case],
                ignored: ignored.clone(),
                ..Links::default()
            };
            links.compare(&compiled).is_ok()
        };
        assert!(has("e2e", "disk", "moves::back", ""));
        assert!(has("test", "roost-types", "tests::parses", ""));
        assert!(!has("e2e", "disk", "back", ""));
        assert!(!has("e2e", "mesh", "moves::back", ""));
        assert!(!has("package", "roost-types", "tests::parses", ""));
        assert!(has("e2e", "disk", "back", "late"));
        assert!(has("proxy", "roost-types", "back", ""));
        assert!(has("e2e", "macos", "back", ""));
        let unseen = Links::default().compare(&compiled).unwrap_err().to_string();
        let expected = "the scan does not see the ignored test moves::back of disk";
        assert_eq!(unseen, expected);
        // The library of a package that has the name of the suite.
        let elsewhere = Links {
            ignored: [("disk".to_owned(), "moves::back".to_owned())].into(),
            ..Links::default()
        };
        assert!(elsewhere.compare(&compiled).is_err());
        Ok(())
    }

    fn binary(package: &str, kind: Kind, name: &str) -> Binary {
        Binary {
            package: package.into(),
            kind,
            name: name.into(),
        }
    }

    #[test]
    fn a_test_must_be_in_its_own_binary() {
        let kinds = [
            (Kind::Lib, "worker"),
            (Kind::Bin, "worker::bin/reads"),
            (Kind::Test, "worker::reads"),
            (Kind::Example, "worker::example/reads"),
            (Kind::Bench, "worker::bench/reads"),
        ];
        for (kind, id) in kinds {
            let case = Case {
                kind: "test".into(),
                name: "parses".into(),
                place: "a.rs:1".into(),
                binary: Some(binary("worker", kind, "reads")),
                ..Case::default()
            };
            let links = Links {
                cases: vec![case],
                ..Links::default()
            };
            for (_, other) in kinds {
                let suite = json!({ "testcases": { "parses": { "ignored": false } } });
                let found = links.compare(&json!({ "rust-suites": { other: suite } }));
                let found = found.map_err(|error| error.to_string());
                let missing = format!("a.rs:1: {id} has no test parses");
                assert_eq!(found, if id == other { Ok(()) } else { Err(missing) });
            }
        }
    }

    #[test]
    fn a_workspace_build_can_enable_features_the_test_excludes() {
        let case = Case {
            kind: "test".into(),
            name: "stock".into(),
            binary: Some(binary("worker", Kind::Lib, "worker")),
            without_features: ["images".into()].into(),
            ..Case::default()
        };
        let mut links = Links {
            cases: vec![case.clone()],
            ..Links::default()
        };
        let workspace = json!({ "rust-suites": {} });
        assert!(links.compare(&workspace).is_ok());
        links.cases[0].without_features.clear();
        assert!(links.compare(&workspace).is_err());
        assert!(!links.cases[0].matches(&case));
    }

    #[test]
    fn a_list_needs_only_the_tests_of_its_architecture() {
        let case = Case {
            kind: "test".into(),
            name: "parses".into(),
            place: "a.rs:1".into(),
            binary: Some(binary("worker", Kind::Lib, "worker")),
            needs_host_arch: Some("aarch64".into()),
            ..Case::default()
        };
        let links = Links {
            cases: vec![case],
            ..Links::default()
        };
        let compare = |build: Value| {
            let list = json!({ "rust-build-meta": build, "rust-suites": {} });
            links.compare(&list).map_err(|error| error.to_string())
        };
        let platform =
            |arch: &str| json!({ "platform": { "triple": format!("{arch}-unknown-linux-gnu") } });
        let missing = Err("a.rs:1: worker has no test parses".to_owned());
        let native = |arch| json!({ "platforms": { "host": platform(arch), "targets": [] } });
        assert_eq!(compare(native("x86_64")), Ok(()));
        assert_eq!(compare(native("aarch64")), missing);
        let cross = |host, target| {
            let targets = [platform(target)];
            json!({ "platforms": { "host": platform(host), "targets": targets } })
        };
        assert_eq!(compare(cross("aarch64", "x86_64")), Ok(()));
        assert_eq!(compare(cross("x86_64", "aarch64")), missing);
        let older = json!({ "target-platforms": [{ "triple": "aarch64-unknown-linux-gnu" }] });
        assert_eq!(compare(older), missing);
        let unknown =
            "a.rs:1: parses needs aarch64, but the list does not name a platform".to_owned();
        assert_eq!(compare(Value::Null), Err(unknown));
    }
}
