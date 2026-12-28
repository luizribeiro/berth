use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context as _, Result, ensure};
use syn::{Expr, Item, Lit, Meta};

use super::Case;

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

#[derive(Default)]
pub(super) struct Tests {
    pub cases: Vec<Case>,
    pub unmapped: Vec<String>,
}

impl Tests {
    fn rust(&mut self, file: &Path, base: Case, module: &str) -> Result<()> {
        let source = fs::read_to_string(file)?;
        if !source.contains("#[ignore") {
            return Ok(());
        }
        self.items(&syn::parse_file(&source)?.items, &base, module)
    }

    fn items(&mut self, items: &[Item], base: &Case, module: &str) -> Result<()> {
        for item in items {
            if let Item::Mod(nested) = item
                && let Some((_, inner)) = &nested.content
            {
                self.items(inner, base, &format!("{module}{}::", nested.ident))?;
            }
            let Item::Fn(function) = item else { continue };
            let Some(ignore) = function
                .attrs
                .iter()
                .find(|attr| attr.path().is_ident("ignore"))
            else {
                continue;
            };
            let name = format!("{module}{}", function.sig.ident);
            let label = format!("{}::{name}", base.suite);
            let reason = match &ignore.meta {
                Meta::NameValue(meta) => match &meta.value {
                    Expr::Lit(literal) => match &literal.lit {
                        Lit::Str(value) => value.value(),
                        _ => anyhow::bail!("{label} needs a literal ignore reason"),
                    },
                    _ => anyhow::bail!("{label} needs a literal ignore reason"),
                },
                _ => String::new(),
            };
            let Some((_, text)) = reason.split_once(';') else {
                self.unmapped.push(label);
                continue;
            };
            let case = Case {
                name,
                ..base.clone()
            };
            self.cases
                .extend(claims(&case, text).with_context(|| label)?);
        }
        Ok(())
    }

    fn e2e(&mut self, directory: &Path, suite: Option<&str>) -> Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("invalid test path")?;
            if path.is_dir() && path.join("main.rs").is_file() {
                self.e2e(&path, Some(stem))?;
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let (module, variant) = match (suite, stem) {
                    (None, _) | (_, "main") => (String::new(), ""),
                    (Some("macos"), "image_worker_stock") => ("image_worker::".into(), ""),
                    (Some("macos"), "image_worker") => {
                        ("image_worker::".into(), "wasmi-image-worker")
                    }
                    _ => (format!("{stem}::"), ""),
                };
                self.rust(
                    &path,
                    Case {
                        suite: suite.unwrap_or(stem).into(),
                        variant: variant.into(),
                        kind: "e2e".into(),
                        ..Case::default()
                    },
                    &module,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn read(root: &Path) -> Result<Self> {
        let mut tests = Self::default();
        tests.e2e(&root.join("crates/tests/e2e/tests"), None)?;
        for (kind, package, path, module, variant) in [
            (
                "proxy",
                "roost-vmm-proxy",
                "bin/vmm-proxy/src/tests/vz.rs",
                "tests::vz::",
                "",
            ),
            (
                "proxy",
                "roost-vmm-proxy",
                "bin/vmm-proxy/src/tests/hvf.rs",
                "tests::hvf::",
                "",
            ),
            (
                "proxy",
                "roost-backup",
                "daemon/backup/src/tests/darwin.rs",
                "tests::darwin::",
                "",
            ),
            (
                "proxy",
                "roost-archive",
                "bin/archive/tests/darwin.rs",
                "",
                "",
            ),
            (
                "package",
                "roost-backup",
                "daemon/backup/src/tests.rs",
                "tests::",
                "",
            ),
            (
                "package",
                "roost-storage",
                "daemon/storage/src/inspect.rs",
                "inspect::",
                "wasmi-image-worker",
            ),
            (
                "package",
                "roost-image-worker",
                "bin/image-worker/src/broker/guest_tests.rs",
                "broker::guest_tests::",
                "wasmi-image-worker",
            ),
            (
                "package",
                "roost-image-codec",
                "portable/image-codec/tests/debian.rs",
                "",
                "",
            ),
        ] {
            tests.rust(
                &root.join("crates").join(path),
                Case {
                    kind: kind.into(),
                    suite: package.into(),
                    variant: variant.into(),
                    ..Case::default()
                },
                module,
            )?;
        }
        let dir = root.join("nix/tests");
        let mut nix: BTreeMap<String, String> =
            toml::from_str(&fs::read_to_string(dir.join("evidence.toml"))?)?;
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
                        ..Case::default()
                    };
                    tests
                        .cases
                        .extend(claims(&base, &text).with_context(|| name.to_owned())?);
                } else {
                    tests.unmapped.push(format!("nix::{name}"));
                }
            }
        }
        ensure!(nix.is_empty(), "missing Nix tests {:?}", nix.keys());
        tests.unmapped.sort();
        Ok(tests)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_modules_keep_the_full_test_path() -> Result<()> {
        let file = syn::parse_file(
            r#"
            mod tests {
                mod deeper {
                    #[test]
                    #[ignore = "needs a fixture; shows image.inspect on any"]
                    fn probe() {}
                }
                #[test]
                #[ignore]
                fn unlinked() {}
            }
        "#,
        )?;
        let base = Case {
            kind: "package".into(),
            suite: "worker".into(),
            variant: "wasmi-image-worker".into(),
            ..Case::default()
        };
        let mut tests = Tests::default();
        tests.items(&file.items, &base, "inspect::")?;
        assert_eq!(tests.unmapped, ["worker::inspect::tests::unlinked"]);
        assert_eq!(tests.cases.len(), 1);
        assert_eq!(tests.cases[0].name, "inspect::tests::deeper::probe");
        assert_eq!(tests.cases[0].variant, base.variant);
        Ok(())
    }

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
