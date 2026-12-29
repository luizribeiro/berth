use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Result, bail, ensure};
use proc_macro2::LineColumn;
use syn::{
    Attribute, Expr, ItemMod, Lit, Meta, Path, Token, ext::IdentExt as _, punctuated::Punctuated,
    spanned::Spanned as _,
};

use super::{Binary, Case};

/// What the build script of the image worker sets, and the feature and the variable that it needs.
const GUEST: [&str; 3] = [
    "roost_image_worker_guest",
    "wasmi-image-worker",
    "ROOST_IMAGE_WORKER_GUEST",
];

/// Whether a path is this name. The compiler takes a raw one for the same.
fn is(path: &Path, name: &str) -> bool {
    path.get_ident().is_some_and(|ident| ident.unraw() == name)
}

/// The text of `name = "text"`.
pub(super) fn value(meta: &Meta, name: &str) -> Option<String> {
    if let Meta::NameValue(pair) = meta
        && is(&pair.path, name)
        && let Expr::Lit(literal) = &pair.value
        && let Lit::Str(text) = &literal.lit
    {
        return Some(text.value());
    }
    None
}

/// What `#[cfg_attr]` has, beginning with its condition.
fn parts(attribute: &Attribute) -> syn::Result<Vec<Meta>> {
    let list = Punctuated::<Meta, Token![,]>::parse_terminated;
    Ok(attribute.parse_args_with(list)?.into_iter().collect())
}

/// The file or directory in `#[path]`, with its condition if `#[cfg_attr]` has it.
fn path(attribute: &Attribute) -> Option<(Option<Meta>, String)> {
    if !is(attribute.path(), "cfg_attr") {
        return Some((None, value(&attribute.meta, "path")?));
    }
    // The gate of the module reports an attribute without parts.
    let mut parts = parts(attribute).ok()?.into_iter();
    let condition = parts.next()?;
    let path = parts.find_map(|meta| value(&meta, "path"))?;
    Some((Some(condition), path))
}

/// The conditions in `all`, `any` or `not`.
fn operands(condition: &Meta) -> Option<(String, Vec<Meta>)> {
    let Meta::List(list) = condition else {
        return None;
    };
    let name = list.path.get_ident()?.to_string();
    if !["all", "any", "not"].contains(&name.as_str()) {
        return None;
    }
    let parts = Punctuated::<Meta, Token![,]>::parse_terminated;
    let parts = list.parse_args_with(parts).ok()?;
    Some((name, parts.into_iter().collect()))
}

/// Whether a condition is true or false for the tests on every host of the runner.
fn known(condition: &Meta) -> Option<bool> {
    let Some((name, parts)) = operands(condition) else {
        let has = |name| matches!(condition, Meta::Path(path) if is(path, name));
        return match () {
            () if has("test") || has("unix") => Some(true),
            () if has("windows") => Some(false),
            () => None,
        };
    };
    let parts = Vec::from_iter(parts.iter().map(known));
    if name == "not" {
        return parts.first()?.map(|is| !is);
    }
    let decisive = name == "any";
    if parts.contains(&Some(decisive)) {
        Some(decisive)
    } else if parts.contains(&None) {
        None
    } else {
        Some(!decisive)
    }
}

/// A condition on one line.
fn text(condition: &Meta) -> String {
    let text = condition.span().source_text().unwrap_or_default();
    Vec::from_iter(text.split_whitespace()).join(" ")
}

/// A file or an inline module of it, with what Cargo needs to compile and run its tests.
#[derive(Clone, Default)]
pub(super) struct Module {
    pub(super) path: PathBuf,
    /// What `#[path]` starts from.
    pub(super) dir: PathBuf,
    /// Where the files of its modules are.
    pub(super) children: PathBuf,
    pub(super) package: String,
    pub(super) binary: Option<Binary>,
    /// The name of its suite for `just e2e`.
    pub(super) e2e: Option<String>,
    /// What the names of its tests begin with, including the last separator.
    pub(super) name: String,
    pub(super) features: BTreeSet<String>,
    /// Features that no build with its tests has.
    pub(super) without: BTreeSet<String>,
    /// Features of this package, including the ones enabled by default.
    pub(super) turns_on: Arc<BTreeMap<String, Vec<String>>>,
    /// Each condition about the system.
    pub(super) systems: BTreeSet<String>,
    /// Each architecture that the tests must be compiled for. The guests can have another.
    pub(super) host_archs: BTreeSet<String>,
    /// The variable that the build needs.
    pub(super) env: Option<String>,
    /// Conditions that the runner cannot meet or does not know.
    pub(super) unclear: BTreeSet<String>,
}

impl Module {
    pub(super) fn place(&self, at: LineColumn) -> String {
        format!("{}:{}", self.path.display(), at.line)
    }

    /// `beside` is whether the files of its modules share its directory, as they do for `mod.rs`.
    pub(super) fn file(mut self, path: PathBuf, beside: bool) -> Self {
        self.children = path.with_extension("");
        self.dir = path.with_file_name("");
        if beside {
            self.children.clone_from(&self.dir);
        }
        self.path = path;
        self
    }

    pub(super) fn gate(&mut self, attributes: &[Attribute]) {
        for attribute in attributes {
            let is_clear = if is(attribute.path(), "cfg") {
                let condition = attribute.parse_args();
                condition.map(|c| self.require(&c, true)).is_ok()
            } else if is(attribute.path(), "cfg_attr") {
                // A gate in it depends on another condition.
                let is_gate = |m: &Meta| is(m.path(), "cfg") || is(m.path(), "cfg_attr");
                parts(attribute).is_ok_and(|parts| !parts.iter().skip(1).any(is_gate))
            } else {
                true
            };
            if !is_clear {
                self.unclear.insert(text(&attribute.meta));
            }
        }
    }

    /// Records what a build needs for a condition to be `wanted`. Only a claim makes an unclear one
    /// an error, because most conditions are about code that no claim is for.
    fn require(&mut self, condition: &Meta, wanted: bool) {
        let fixed = known(condition);
        if fixed == Some(wanted) {
            return;
        }
        if let (None, Some((name, mut parts))) = (fixed, operands(condition)) {
            if name == "not" {
                for part in &parts {
                    self.require(part, !wanted);
                }
                return;
            }
            let needs_all = (name == "all") == wanted;
            if !needs_all {
                parts.retain(|part| known(part).is_none());
            }
            if needs_all || parts.len() == 1 {
                for part in &parts {
                    self.require(part, wanted);
                }
                return;
            }
        }
        if let Some(feature) = value(condition, "feature") {
            let features = if wanted {
                &mut self.features
            } else {
                &mut self.without
            };
            features.insert(feature);
            return;
        }
        let mut text = text(condition);
        if !wanted {
            text = format!("not({text})");
        } else if let Some(system) = value(condition, "target_os") {
            self.systems.insert(system);
            return;
        } else if let Some(arch) = value(condition, "target_arch") {
            self.host_archs.insert(arch);
            return;
        } else if matches!(condition, Meta::Path(path) if is(path, GUEST[0])) {
            self.features.insert(GUEST[1].into());
            self.env = Some(GUEST[2].into());
            return;
        }
        let conditions = if text.contains("target_os") {
            &mut self.systems
        } else {
            &mut self.unclear
        };
        conditions.insert(text);
    }

    /// Records that another file of a module has `condition`. The source has no place to say what
    /// that leaves for this one, so it is the other host of the runner.
    fn leave(&mut self, condition: &Meta) {
        for (key, hosts, needed) in [
            ("target_os", ["linux", "macos"], &mut self.systems),
            ("target_arch", ["aarch64", "x86_64"], &mut self.host_archs),
        ] {
            let taken = value(condition, key);
            if let Some(taken) = hosts.iter().position(|h| Some(*h) == taken.as_deref()) {
                needed.insert(hosts[1 - taken].into());
                return;
            }
        }
        self.require(condition, false);
    }

    /// The places of a module, more than one if its file depends on the system.
    pub(super) fn module(&self, item: &ItemMod) -> Vec<Self> {
        let name = item.ident.to_string();
        let mut module = self.clone();
        module.gate(&item.attrs);
        module.name += &format!("{name}::");
        let paths = item.attrs.iter().filter_map(|a| Some((a, path(a)?)));
        if item.content.is_some() {
            // Such a path moves the files of the modules in it, which the scan does not follow.
            let moves = paths.map(|(attribute, _)| text(&attribute.meta));
            module.unclear.extend(moves);
            module.children.push(name);
            module.dir.clone_from(&module.children);
            return vec![module];
        }
        let mut found = Vec::new();
        // The first path that has its condition is the only one.
        let mut usual = module;
        for (_, (condition, path)) in paths {
            let mut module = usual.clone();
            if let Some(condition) = &condition {
                module.require(condition, true);
                usual.leave(condition);
            }
            found.push(module.file(self.dir.join(path), true));
            if condition.is_none() {
                return found;
            }
        }
        let own = self.children.join(&name).join("mod.rs");
        let usual = if own.is_file() {
            usual.file(own, true)
        } else {
            usual.file(self.children.join(name + ".rs"), false)
        };
        // Other systems have the usual file if every other path has a condition.
        if found.is_empty() || usual.path.is_file() {
            found.push(usual);
        }
        found
    }

    /// All features of the smallest build with its tests.
    fn enabled(&self) -> BTreeSet<&str> {
        let mut enabled = BTreeSet::new();
        let mut next = Vec::from_iter(self.features.iter().map(String::as_str));
        next.push("default");
        while let Some(feature) = next.pop() {
            if enabled.insert(feature) {
                let more = self.turns_on.get(feature).into_iter().flatten();
                next.extend(more.map(String::as_str));
            }
        }
        enabled
    }

    /// `slow` is whether only a run that asks for it has the test.
    pub(super) fn case(&self, name: &str, attributes: &[Attribute], slow: bool) -> Result<Case> {
        let mut module = self.clone();
        module.gate(attributes);
        let unclear = Vec::from_iter(module.unclear.iter().map(String::as_str)).join(", ");
        ensure!(
            unclear.is_empty(),
            "the runner cannot ensure {unclear} for a test"
        );
        let enabled = module.enabled();
        let mut without = module.without.iter();
        if let Some(feature) = without.find(|feature| enabled.contains(feature.as_str())) {
            bail!("a test cannot be without the feature {feature}, which its build has");
        }
        let archs = Vec::from_iter(module.host_archs.iter().map(String::as_str));
        let needs_host_arch = match archs[..] {
            [] => None,
            [arch @ ("aarch64" | "x86_64")] => Some(arch.to_owned()),
            _ => bail!("no host of the runner has a test for {archs:?}"),
        };
        let systems = Vec::from_iter(module.systems.iter().map(String::as_str));
        let kind = match (&module.e2e, slow, &systems[..]) {
            // The runner knows the system of a suite by its name.
            (Some(_), true, []) => "e2e",
            (Some(suite), true, ["macos"]) if suite == "macos" => "e2e",
            (Some(suite), true, ["linux"]) if suite != "macos" => "e2e",
            (None, true, ["macos"]) => "proxy",
            (None, true, [] | ["linux"]) => "package",
            (_, false, ["macos"]) => "macos-test",
            (_, false, ["linux"]) => "linux-test",
            (_, false, []) => "test",
            _ => bail!("cannot tell which systems have a test for {systems:?}"),
        };
        let is_macos = systems == ["macos"];
        let suite = module.e2e.filter(|_| slow).unwrap_or(module.package);
        Ok(Case {
            kind: kind.into(),
            suite,
            name: format!("{}{name}", module.name),
            variant: Vec::from_iter(module.features).join(","),
            binary: module.binary,
            needs_host_arch,
            without_features: module.without,
            needs_env: module.env,
            is_macos,
            ..Case::default()
        })
    }
}
