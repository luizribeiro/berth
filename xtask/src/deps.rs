use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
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
    /// The only workspace crates allowed, besides the roots.
    workspace: BTreeSet<String>,
    forbid: BTreeSet<String>,
    #[serde(default)]
    forbid_features: BTreeMap<String, BTreeSet<String>>,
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
                && !self.workspace.contains(name)
                && !self.roots.contains(name);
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
}
