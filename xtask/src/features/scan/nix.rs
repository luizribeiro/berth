use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context as _, Result, bail, ensure};

use super::{Anchor, Case, Links, STRAY, claims, files, is_claim, is_key, strays};

/// Reads the comment at the top of each Nix file. A NixOS test links itself there, and a file can
/// name a behavior that no Rust item has.
pub(super) fn read(root: &Path, links: &mut Links) -> Result<()> {
    let tests = Path::new("nix/tests");
    for path in files(root, "nix", "nix")? {
        let is_test = path.parent() == Some(tests);
        let name = path.file_stem().and_then(|name| name.to_str());
        let mut case = Case {
            suite: name.context("invalid Nix file name")?.into(),
            kind: "nix".into(),
            ..Case::default()
        };
        case.name.clone_from(&case.suite);
        let text = fs::read_to_string(root.join(&path))?;
        let mut links_at = BTreeSet::new();
        let mut clauses = Vec::new();
        let header = text.lines().take_while(|line| line.starts_with('#'));
        for (index, line) in header.enumerate() {
            let line = line.trim_start_matches('#').trim();
            let place = format!("{}:{}", path.display(), index + 1);
            if is_claim(line) {
                ensure!(is_test, "{place}: only a test in {} runs", tests.display());
                if clauses.is_empty() {
                    case.place = place;
                }
                clauses.push(line);
            } else if let Some(feature) = line.strip_prefix("feature ") {
                let named = feature.split_once(": ").filter(|(key, _)| is_key(key));
                let (key, description) =
                    named.with_context(|| format!("{place}: expected 'feature <key>: <text>'"))?;
                let anchor = Anchor {
                    place,
                    file: path.clone(),
                    item: None,
                    description: Some(description.into()),
                };
                links.keys.push((key.into(), anchor));
            } else {
                continue;
            }
            links_at.insert(index + 1);
        }
        if let Some(line) = strays(&text, "#", &links_at).first() {
            bail!("{}:{line}: {STRAY}", path.display());
        }
        if !clauses.is_empty() {
            let cases = claims(&case, &clauses.join(";")).with_context(|| case.place.clone())?;
            links.cases.extend(cases);
        } else if is_test {
            links.unmapped.push(format!("nix::{}", case.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(files: &[(&str, &str)]) -> Result<Links> {
        let root = tempfile::tempdir()?;
        for (name, text) in files {
            let path = root.path().join("nix").join(name);
            std::fs::create_dir_all(path.parent().context("no directory")?)?;
            std::fs::write(path, text)?;
        }
        let mut links = Links::default();
        read(root.path(), &mut links)?;
        Ok(links)
    }

    fn error(files: &[(&str, &str)]) -> String {
        links(files).map_or_else(|error| format!("{error:#}"), |_| String::new())
    }

    const MOVING: &str =
        "# Two hosts.\n#\n# shows vm.move on any\n# refuses vm.stop on any\n{ }:\n{ }\n";

    #[test]
    fn a_test_has_its_claims_at_the_top() -> Result<()> {
        let found = links(&[
            ("tests/moving.nix", MOVING),
            ("tests/silent.nix", "{ }\n"),
            ("tests/lib/guest.nix", "{ }\n"),
        ])?;
        assert_eq!(found.cases.len(), 1);
        assert_eq!(found.cases[0].name, "moving");
        assert_eq!(found.cases[0].shows, ["vm.move"]);
        assert_eq!(found.cases[0].refuses, ["vm.stop"]);
        assert_eq!(found.unmapped, ["nix::silent"]);
        let typo = error(&[("tests/moving.nix", &MOVING.replace(" on any", ""))]);
        assert!(typo.starts_with("nix/tests/moving.nix:3: "), "{typo}");
        let elsewhere = error(&[("tests/moving.nix", MOVING), ("module.nix", MOVING)]);
        assert!(elsewhere.starts_with("nix/module.nix:3: "), "{elsewhere}");
        Ok(())
    }

    #[test]
    fn a_claim_with_a_mistake_is_an_error() -> Result<()> {
        for line in [
            "# Shows vm.stop on any",
            "# Text; shows vm.stop on any",
            "#   kvm-x86_64",
            "\n  # shows vm.stop on any",
            "\n# shows vm.stop at any",
            "\n/* shows vm.stop on any */",
            "\n{ a = 1; # shows vm.stop on any",
            "\n# feature vm.late: Too late.",
            "# Feature vm.late: Not one.",
        ] {
            let text = format!("# shows vm.move on any\n{line}\n");
            let place = format!("nix/tests/late.nix:{}: ", text.lines().count());
            let found = error(&[("tests/late.nix", &text)]);
            assert!(found.starts_with(&place), "{found}");
        }
        let tight = links(&[("tests/tight.nix", "#shows vm.move on any\n#\n# Text.\n")])?;
        assert_eq!(tight.cases[0].shows, ["vm.move"]);
        Ok(())
    }

    #[test]
    fn a_file_names_a_behavior_that_only_nix_has() -> Result<()> {
        let package = "# The agent.\n#\n#  feature agent.install: Installing starts it.\n{ }\n";
        let test = ("tests/moving.nix", MOVING);
        let found = links(&[test, ("guest/package.nix", package)])?;
        let (key, anchor) = found.keys.first().context("no key")?;
        assert_eq!(key, "agent.install");
        assert_eq!(anchor.file, Path::new("nix/guest/package.nix"));
        assert_eq!(anchor.description.as_deref(), Some("Installing starts it."));
        let bare = error(&[test, ("a.nix", "# feature agent.install\n{ }\n")]);
        assert!(bare.starts_with("nix/a.nix:1: expected"), "{bare}");
        Ok(())
    }
}
