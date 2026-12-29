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
use serde::Serialize;
use serde_json::Value;

use super::Case;

/// Where a behavior has its name.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Anchor {
    /// The file and line, for errors.
    #[serde(skip)]
    pub place: String,
    file: PathBuf,
    /// Nothing for a whole Nix file.
    item: Option<String>,
    /// The first sentence about it.
    #[serde(skip)]
    pub description: Option<String>,
}

#[derive(Default)]
pub(super) struct Links {
    pub cases: Vec<Case>,
    /// Ignored tests and NixOS tests that do not say what they show.
    pub unmapped: Vec<String>,
    /// All ignored tests, also those that only another test starts.
    ignored: BTreeSet<String>,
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
        for binary in binaries.context("not a list of tests")?.values() {
            for (name, test) in binary["testcases"].as_object().into_iter().flatten() {
                let suites = ["package-name", "binary-name"].map(|suite| binary[suite].as_str());
                let is_slow = test["ignored"] == true;
                let is_known = |suite: &str| self.ignored.contains(&format!("{suite}::{name}"));
                ensure!(
                    !is_slow || suites.into_iter().flatten().any(is_known),
                    "the scan does not see the ignored test {name} of {}",
                    suites[1].unwrap_or_default()
                );
                names.extend(suites.map(|suite| (suite, name, is_slow)));
            }
        }
        for case in self.cases.iter().filter(|case| !case.is_macos) {
            let is_slow = match case.kind.as_str() {
                "e2e" | "package" => true,
                "test" | "linux-test" => false,
                _ => continue,
            };
            ensure!(
                !case.variant.is_empty()
                    || names.contains(&(Some(&case.suite), &case.name, is_slow)),
                "{}: {} has no test {}",
                case.place,
                case.suite,
                case.name
            );
        }
        Ok(())
    }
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
        let ignored = BTreeSet::from(["disk::moves::back".to_owned()]);
        let has = |kind: &str, suite: &str, name: &str, variant: &str| {
            let case = Case {
                kind: kind.into(),
                suite: suite.into(),
                name: name.into(),
                variant: variant.into(),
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
        Ok(())
    }
}
