use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, bail, ensure};
use cargo_metadata::{DependencyKind, MetadataCommand};
use serde::Deserialize;

const TARGET: &str = "wasm32-unknown-unknown";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Rules {
    layer: Vec<Layer>,
    closure: Vec<Closure>,
    #[serde(default)]
    source: Vec<SourceRule>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Layer {
    name: String,
    peers: bool,
    #[serde(default)]
    portable: bool,
    crates: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Closure {
    name: String,
    roots: BTreeSet<String>,
    /// The only workspace crates allowed, besides the roots. Any of them when absent.
    workspace: Option<BTreeSet<String>>,
    forbid: BTreeSet<String>,
    #[serde(default)]
    forbid_features: BTreeMap<String, BTreeSet<String>>,
}

/// Text that only some files may contain.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct SourceRule {
    name: String,
    text: String,
    /// Files and directories, relative to the repository.
    allow: BTreeSet<PathBuf>,
}

type Graph = BTreeMap<String, BTreeSet<String>>;
/// Every crate a root is built from, with its enabled features.
type Tree = BTreeMap<String, BTreeSet<String>>;

impl Rules {
    fn load(root: &Path) -> anyhow::Result<Self> {
        let path = root.join("xtask/layers.toml");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(toml::from_str(&text)?)
    }

    fn check_layers(&self, graph: &Graph) -> Vec<String> {
        let mut errors = Vec::new();
        let mut layers = BTreeMap::new();
        for (index, layer) in self.layer.iter().enumerate() {
            for name in &layer.crates {
                if layers.insert(name.as_str(), index).is_some() {
                    errors.push(format!("{name} is in more than one layer"));
                }
                if !graph.contains_key(name) {
                    errors.push(format!("{name} is in layers.toml but not in the workspace"));
                }
            }
        }
        for (name, dependencies) in graph {
            let Some(&own) = layers.get(name.as_str()) else {
                errors.push(format!("{name} is in no layer of layers.toml"));
                continue;
            };
            for dependency in dependencies {
                let Some(&other) = layers.get(dependency.as_str()) else {
                    continue;
                };
                if other > own || (other == own && !self.layer[own].peers) {
                    errors.push(format!(
                        "{name} ({}) must not depend on {dependency} ({})",
                        self.layer[own].name, self.layer[other].name
                    ));
                }
            }
        }
        errors
    }
}

impl Closure {
    fn check(&self, root: &str, tree: &Tree, workspace: &Graph) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, features) in tree {
            let foreign = workspace.contains_key(name)
                && !self.roots.contains(name)
                && self
                    .workspace
                    .as_ref()
                    .is_some_and(|allowed| !allowed.contains(name));
            if foreign || self.forbid.contains(name) {
                errors.push(format!("{root} ({}) must not contain {name}", self.name));
            }
            for feature in self.forbid_features.get(name).into_iter().flatten() {
                if features.contains(feature) {
                    errors.push(format!(
                        "{root} ({}) must not enable {name}/{feature}",
                        self.name
                    ));
                }
            }
        }
        errors
    }
}

impl SourceRule {
    fn check(&self, file: &Path, content: &str) -> Vec<String> {
        if self.allow.iter().any(|allowed| file.starts_with(allowed)) {
            return Vec::new();
        }
        content
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(&self.text))
            .map(|(index, _)| {
                format!(
                    "{}:{} must not name {} ({})",
                    file.display(),
                    index + 1,
                    self.text,
                    self.name
                )
            })
            .collect()
    }

    /// Whoever adds the text to such a file later would not hear about the rule.
    fn stale(&self, files: &[(PathBuf, String)]) -> Vec<String> {
        let has_text = |allowed: &&PathBuf| {
            let mut below = files.iter().filter(|(file, _)| file.starts_with(allowed));
            below.any(|(_, content)| content.contains(&self.text))
        };
        let stale = self.allow.iter().filter(|allowed| !has_text(allowed));
        stale
            .map(|allowed| {
                format!(
                    "{} may name {} ({}) but does not, remove it from layers.toml",
                    allowed.display(),
                    self.text,
                    self.name
                )
            })
            .collect()
    }
}

/// Every Rust file of the product, with its path relative to the repository.
fn sources(root: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::from("crates")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let path = dir.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let content = std::fs::read_to_string(root.join(&path))?;
                files.push((path, content));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn workspace_graph(root: &Path) -> anyhow::Result<Graph> {
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    let names: BTreeSet<String> = metadata
        .packages
        .iter()
        .map(|package| package.name.to_string())
        .collect();
    Ok(metadata
        .packages
        .iter()
        .map(|package| {
            let dependencies = package
                .dependencies
                .iter()
                .filter(|dependency| dependency.kind != DependencyKind::Development)
                .filter(|dependency| names.contains(&dependency.name))
                .map(|dependency| dependency.name.clone())
                .collect();
            (package.name.to_string(), dependencies)
        })
        .collect())
}

/// `cargo metadata` merges the features of the whole workspace; `cargo tree` selects one package's.
fn tree(root: &Path, package: &str) -> anyhow::Result<Tree> {
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["tree", "--package", package, "--edges", "normal"])
        .args(["--prefix", "none", "--no-dedupe", "--format", "{p}|{f}"])
        .output()?;
    ensure!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_tree(&String::from_utf8(output.stdout)?)
}

fn parse_tree(text: &str) -> anyhow::Result<Tree> {
    let mut tree = Tree::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (package, features) = line.split_once('|').context("no features in cargo tree")?;
        let name = package.split(' ').next().unwrap_or(package);
        tree.entry(name.to_owned()).or_default().extend(
            features
                .split(',')
                .filter(|feature| !feature.is_empty())
                .map(ToOwned::to_owned),
        );
    }
    ensure!(!tree.is_empty(), "cargo tree printed nothing");
    Ok(tree)
}

pub fn check(root: &Path) -> anyhow::Result<()> {
    let rules = Rules::load(root)?;
    let graph = workspace_graph(root)?;
    let mut errors = rules.check_layers(&graph);
    for closure in &rules.closure {
        for name in &closure.roots {
            errors.extend(closure.check(name, &tree(root, name)?, &graph));
        }
    }
    let files = sources(root)?;
    for rule in &rules.source {
        errors.extend(files.iter().flat_map(|(file, text)| rule.check(file, text)));
        errors.extend(rule.stale(&files));
    }
    if !errors.is_empty() {
        bail!("dependency rules broken:\n  {}", errors.join("\n  "));
    }
    println!("{} crates follow the dependency rules", graph.len());
    Ok(())
}

pub fn wasm(root: &Path) -> anyhow::Result<()> {
    let rules = Rules::load(root)?;
    let mut command = Command::new(env!("CARGO"));
    command
        .current_dir(root)
        .args(["build", "--target", TARGET]);
    for name in rules
        .layer
        .iter()
        .filter(|layer| layer.portable)
        .flat_map(|layer| &layer.crates)
    {
        command.args(["--package", name]);
    }
    ensure!(
        command.status()?.success(),
        "a portable crate does not build for {TARGET}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &[&str])]) -> Graph {
        edges
            .iter()
            .map(|(name, dependencies)| {
                let dependencies = dependencies.iter().map(ToString::to_string).collect();
                ((*name).to_owned(), dependencies)
            })
            .collect()
    }

    fn rules() -> Rules {
        toml::from_str(
            r#"
            [[layer]]
            name = "low"
            peers = true
            crates = ["a", "b"]
            [[layer]]
            name = "high"
            peers = false
            crates = ["c", "d"]
            [[closure]]
            name = "small"
            roots = ["c"]
            workspace = ["a"]
            forbid = ["tokio"]
            forbid-features = { relay = ["server"] }
            [[closure]]
            name = "careful"
            roots = ["d"]
            forbid = ["b"]
            [[source]]
            name = "keys"
            text = "Key::mint"
            allow = ["crates/a", "crates/c/src/wiring.rs"]
            "#,
        )
        .unwrap()
    }

    #[test]
    fn dependencies_downwards_and_between_peers_are_allowed() {
        let graph = graph(&[("a", &["b"]), ("b", &[]), ("c", &["a"]), ("d", &["b"])]);
        assert!(rules().check_layers(&graph).is_empty());
    }

    #[test]
    fn dependencies_upwards_and_between_closed_peers_are_refused() {
        let graph = graph(&[("a", &["c"]), ("b", &[]), ("c", &["d"]), ("d", &[])]);
        assert_eq!(
            rules().check_layers(&graph),
            [
                "a (low) must not depend on c (high)",
                "c (high) must not depend on d (high)",
            ]
        );
    }

    #[test]
    fn a_crate_must_be_in_the_table_and_in_the_workspace() {
        let graph = graph(&[("a", &[]), ("b", &[]), ("c", &[]), ("new", &[])]);
        assert_eq!(
            rules().check_layers(&graph),
            [
                "d is in layers.toml but not in the workspace",
                "new is in no layer of layers.toml",
            ]
        );
    }

    #[test]
    fn a_closure_refuses_crates_and_features() {
        let workspace = graph(&[("a", &[]), ("b", &[]), ("c", &[])]);
        let tree = parse_tree(
            "c v0.1.0 (/src/c)|\na v0.1.0 (/src/a)|\nb v0.1.0 (/src/b)|\n\
             relay v1.0.0|tls,server\ntokio v1.0.0|rt\nserde v1.0.0|std\n",
        )
        .unwrap();
        assert_eq!(
            rules().closure[0].check("c", &tree, &workspace),
            [
                "c (small) must not contain b",
                "c (small) must not enable relay/server",
                "c (small) must not contain tokio",
            ]
        );
    }

    #[test]
    fn a_closure_without_a_list_only_refuses_what_it_names() {
        let workspace = graph(&[("a", &[]), ("b", &[]), ("d", &[])]);
        let tree = parse_tree("d v0.1.0|\na v0.1.0|\nb v0.1.0|\ntokio v1.0.0|\n").unwrap();
        assert_eq!(
            rules().closure[1].check("d", &tree, &workspace),
            ["d (careful) must not contain b"]
        );
    }

    #[test]
    fn a_source_rule_names_the_line_and_spares_the_allowed_files() {
        let rules = rules();
        let check = |file: &str| rules.source[0].check(Path::new(file), "\nlet k = Key::mint();\n");
        assert_eq!(
            check("crates/c/src/lib.rs"),
            ["crates/c/src/lib.rs:2 must not name Key::mint (keys)"]
        );
        assert_eq!(check("crates/ab/src/lib.rs").len(), 1);
        assert!(check("crates/a/src/deep/er.rs").is_empty());
        assert!(check("crates/c/src/wiring.rs").is_empty());
    }

    #[test]
    fn a_source_rule_allows_only_files_that_need_it() {
        let rule = &rules().source[0];
        let file = |path: &str, content: &str| (path.into(), content.to_owned());
        let uses = file("crates/a/src/deep/er.rs", "Key::mint()");
        let stale = "crates/c/src/wiring.rs may name Key::mint (keys) but does not, \
                     remove it from layers.toml";
        let wiring = |content| file("crates/c/src/wiring.rs", content);
        assert!(
            rule.stale(&[uses.clone(), wiring("Key::mint()")])
                .is_empty()
        );
        assert_eq!(rule.stale(&[uses.clone(), wiring("")]), [stale]);
        assert_eq!(rule.stale(&[uses]), [stale]);
    }
}
