use std::{collections::BTreeSet, path::PathBuf};

use anyhow::{Result, bail};
use proc_macro2::LineColumn;
use syn::{Attribute, Expr, ItemMod, Lit, Meta, Token, punctuated::Punctuated};

use super::Case;

/// The text of `name = "text"`.
pub(super) fn value(meta: &Meta, name: &str) -> Option<String> {
    if let Meta::NameValue(pair) = meta
        && pair.path.is_ident(name)
        && let Expr::Lit(literal) = &pair.value
        && let Lit::Str(text) = &literal.lit
    {
        return Some(text.value());
    }
    None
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
    /// The name of its suite for `just e2e`.
    pub(super) e2e: Option<String>,
    /// What the names of its tests begin with, including the last separator.
    pub(super) name: String,
    pub(super) features: BTreeSet<String>,
    /// Each condition about the system.
    pub(super) systems: BTreeSet<String>,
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

    pub(super) fn gate(&mut self, attributes: &[Attribute]) -> syn::Result<()> {
        for gate in attributes.iter().filter(|a| a.path().is_ident("cfg")) {
            self.require(&gate.parse_args()?)?;
        }
        Ok(())
    }

    /// `any` and `not` leave a choice, so they name no build feature that a test needs.
    fn require(&mut self, condition: &Meta) -> syn::Result<()> {
        self.features.extend(value(condition, "feature"));
        self.systems.extend(value(condition, "target_os"));
        if let Meta::List(list) = condition {
            let text = list.tokens.to_string();
            if list.path.is_ident("all") {
                let conditions = Punctuated::<Meta, Token![,]>::parse_terminated;
                for condition in list.parse_args_with(conditions)? {
                    self.require(&condition)?;
                }
            } else if text.contains("target_os") {
                let name = list.path.require_ident()?;
                self.systems.insert(format!("{name}({text})"));
            }
        }
        Ok(())
    }

    /// The places of a module, more than one if its file depends on the system.
    pub(super) fn module(&self, item: &ItemMod) -> syn::Result<Vec<Self>> {
        let name = item.ident.to_string();
        let mut module = self.clone();
        module.gate(&item.attrs)?;
        module.name += &format!("{name}::");
        if item.content.is_some() {
            module.children.push(name);
            module.dir.clone_from(&module.children);
            return Ok(vec![module]);
        }
        let mut found = Vec::new();
        let mut is_elsewhere = false;
        for attribute in &item.attrs {
            let mut metas = vec![attribute.meta.clone()];
            if attribute.path().is_ident("cfg_attr") {
                let list = Punctuated::<Meta, Token![,]>::parse_terminated;
                metas = attribute.parse_args_with(list)?.into_iter().collect();
            }
            if let Some(path) = metas.iter().find_map(|meta| value(meta, "path")) {
                let mut module = module.clone();
                if metas.len() > 1 {
                    module.require(&metas[0])?;
                } else {
                    is_elsewhere = true;
                }
                found.push(module.file(self.dir.join(path), true));
            }
        }
        let own = self.children.join(&name).join("mod.rs");
        let usual = if own.is_file() {
            module.file(own, true)
        } else {
            module.file(self.children.join(name + ".rs"), false)
        };
        // Other systems have the usual file if every other path has a condition.
        if found.is_empty() || (!is_elsewhere && usual.path.is_file()) {
            found.push(usual);
        }
        Ok(found)
    }

    /// `slow` is whether only a run that asks for it has the test.
    pub(super) fn case(&self, name: &str, attributes: &[Attribute], slow: bool) -> Result<Case> {
        let mut module = self.clone();
        module.gate(attributes)?;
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
            is_macos,
            ..Case::default()
        })
    }
}
