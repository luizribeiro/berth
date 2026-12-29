//! Finds which tests say that they show a feature.

mod module;
mod rust;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};

use super::Case;

#[derive(Default)]
pub(super) struct Links {
    pub cases: Vec<Case>,
    pub unmapped: Vec<String>,
    /// What Cargo compiles.
    files: BTreeSet<PathBuf>,
}

impl Links {
    pub(super) fn read(root: &Path) -> Result<Self> {
        let mut links = rust::read(root)?;
        let dir = root.join("nix/tests");
        let table = "nix/tests/evidence.toml";
        let mut nix: BTreeMap<String, String> =
            toml::from_str(&fs::read_to_string(root.join(table))?)?;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "nix") {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("invalid Nix test name")?;
                if let Some(text) = nix.remove(name) {
                    let base = Case {
                        name: name.into(),
                        suite: name.into(),
                        kind: "nix".into(),
                        place: table.into(),
                        ..Case::default()
                    };
                    links
                        .cases
                        .extend(claims(&base, &text).with_context(|| name.to_owned())?);
                } else {
                    links.unmapped.push(format!("nix::{name}"));
                }
            }
        }
        ensure!(nix.is_empty(), "missing Nix tests {:?}", nix.keys());
        links.unmapped.sort();
        Ok(links)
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
}
