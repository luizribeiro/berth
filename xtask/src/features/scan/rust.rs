use std::{collections::BTreeMap, fs, path::Path, thread};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cargo_metadata::{MetadataCommand, TargetKind};
use proc_macro2::{LineColumn, TokenStream, TokenTree};
use syn::{Attribute, Item, ItemFn, Lit, spanned::Spanned as _};

use super::{Links, claims, files, module::Module};

/// Each `ignore` in an attribute, and the text of its reason.
type Marks = BTreeMap<LineColumn, String>;

/// Finds the marks in all tokens of a file, also those that only a macro gets. `word` is the last one
/// in the attribute around these tokens.
fn marks(tokens: TokenStream, mut word: Option<String>, found: &mut Marks) {
    let is_attribute = word.is_some();
    let mut last = ' ';
    for token in tokens {
        match token {
            TokenTree::Group(group) => {
                let word = (last == '#').then(String::new).or(word.clone());
                marks(group.stream(), word, found);
            }
            TokenTree::Ident(name) if is_attribute => {
                if name == "ignore" {
                    found.insert(name.span().start(), String::new());
                }
                word = Some(name.to_string());
            }
            TokenTree::Literal(literal) => {
                let at = literal.span().start();
                if word.as_ref().is_some_and(|word| word == "ignore")
                    && let Lit::Str(text) = Lit::new(literal)
                {
                    found.insert(at, text.value());
                }
            }
            TokenTree::Punct(mark) => {
                // `#!` begins the attributes of a whole file.
                if (last, mark.as_char()) != ('#', '!') {
                    last = mark.as_char();
                }
                continue;
            }
            TokenTree::Ident(_) => {}
        }
        last = ' ';
    }
}

fn read_tokens(path: &Path) -> Result<(TokenStream, Marks)> {
    let text = fs::read_to_string(path)?;
    let tokens: TokenStream = text.parse().map_err(|error| anyhow!("{error}"))?;
    let mut found = Marks::new();
    marks(tokens.clone(), None, &mut found);
    Ok((tokens, found))
}

/// The files of one Cargo target.
struct Scan<'a> {
    root: &'a Path,
    files: Vec<Module>,
    links: Links,
}

impl Scan<'_> {
    /// Follows modules to every link, also those for other systems and features.
    fn run(mut self) -> Result<Links> {
        while let Some(mut file) = self.files.pop() {
            let name = file.path.display().to_string();
            // `#[path]` can go through `..`.
            file.path = file.path.canonicalize().context(name)?;
            file.path = file.path.strip_prefix(self.root)?.to_owned();
            let name = file.path.display().to_string();
            self.file(file)
                .with_context(|| format!("cannot scan {name}"))?;
        }
        Ok(self.links)
    }

    fn file(&mut self, mut file: Module) -> Result<()> {
        let (tokens, mut marks) = read_tokens(&self.root.join(&file.path))?;
        let syn::File { attrs, items, .. } = syn::parse2(tokens)?;
        file.gate(&attrs)?;
        self.module(&file, &items, &mut marks)?;
        if let Some((at, _)) = marks.first_key_value() {
            bail!(
                "{}: cannot tell what this ignore belongs to",
                file.place(*at)
            );
        }
        self.links.files.insert(file.path);
        Ok(())
    }

    fn module(&mut self, module: &Module, items: &[Item], marks: &mut Marks) -> Result<()> {
        for item in items {
            match item {
                Item::Fn(function) => self.function(module, function, marks)?,
                Item::Mod(item) => {
                    for module in module.module(item)? {
                        match &item.content {
                            Some((_, items)) => self.module(&module, items, marks)?,
                            None => self.files.push(module),
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn function(&mut self, module: &Module, function: &ItemFn, marks: &mut Marks) -> Result<()> {
        let is_test = |a: &Attribute| a.path().segments.last().is_some_and(|s| s.ident == "test");
        if !function.attrs.iter().any(is_test) {
            return Ok(());
        }
        // `cfg_attr` can leave out what it has.
        let ignore = function.attrs.iter().find(|a| a.path().is_ident("ignore"));
        let Some(span) = ignore.map(Attribute::span) else {
            return Ok(());
        };
        let name = function.sig.ident.to_string();
        let suite = module.e2e.as_ref().unwrap_or(&module.package);
        let test = format!("{suite}::{}{name}", module.name);
        self.links.ignored.insert(test.clone());
        let taken = marks.extract_if(span.start()..span.end(), |_, _| true);
        let reason = taken.map(|(_, reason)| reason).collect::<String>();
        let place = module.place(span.start());
        let claimed = reason.split_once(';');
        // Another test starts it by name, and alone it shows nothing.
        if reason.starts_with("only started ") {
            ensure!(
                claimed.is_none(),
                "{place}: a helper process is not a scenario"
            );
            return Ok(());
        }
        let Some((_, clauses)) = claimed else {
            self.links.unmapped.push(test);
            return Ok(());
        };
        let case = module.case(&name, &function.attrs);
        let found = case.and_then(|mut case| {
            case.place.clone_from(&place);
            claims(&case, clauses)
        });
        self.links.cases.extend(found.context(place)?);
        Ok(())
    }
}

/// Reads all that `targets` compile.
fn scan(root: &Path, targets: Vec<Module>) -> Result<Links> {
    let root = &root.canonicalize()?;
    let mut links = Links::default();
    thread::scope(|scope| {
        let scan = |target| Scan {
            root,
            files: vec![target],
            links: Links::default(),
        };
        let start = |target| scope.spawn(move || scan(target).run());
        for scan in Vec::from_iter(targets.into_iter().map(start)) {
            let found = scan.join().map_err(|_| anyhow!("a scan panicked"))??;
            links.cases.extend(found.cases);
            links.unmapped.extend(found.unmapped);
            links.ignored.extend(found.ignored);
            links.files.extend(found.files);
        }
        anyhow::Ok(())
    })?;
    for path in files(root, "crates", "rs")? {
        ensure!(
            links.files.contains(&path) || read_tokens(&root.join(&path))?.1.is_empty(),
            "{} has links, but no crate compiles it",
            path.display()
        );
    }
    Ok(links)
}

pub(super) fn read(root: &Path) -> Result<Links> {
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    let mut targets = Vec::new();
    for package in &metadata.packages {
        for target in &package.targets {
            if target.kind.contains(&TargetKind::CustomBuild) {
                continue;
            }
            let suite = package.name == "roost-e2e" && target.kind.contains(&TargetKind::Test);
            let module = Module {
                package: package.name.to_string(),
                e2e: suite.then(|| target.name.clone()),
                features: target.required_features.iter().cloned().collect(),
                ..Module::default()
            };
            targets.push(module.file(target.src_path.clone().into(), true));
        }
    }
    scan(root, targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scans a crate with these files under `crates/worker`.
    fn links(files: &[(&str, &str)]) -> Result<Links> {
        let root = tempfile::tempdir()?;
        for (name, text) in files {
            let path = root.path().join("crates/worker").join(name);
            fs::create_dir_all(path.parent().context("no directory")?)?;
            fs::write(path, text)?;
        }
        let module = Module {
            package: "worker".into(),
            ..Module::default()
        };
        let target = module.file(root.path().join("crates/worker/src/lib.rs"), true);
        let mut links = scan(root.path(), vec![target])?;
        links.cases.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(links)
    }

    #[test]
    fn a_test_is_found_in_every_kind_of_module() -> Result<()> {
        let tests = links(&[
            (
                "src/lib.rs",
                r#"
                #[cfg(all(test, feature = "images"))]
                mod inspect;
                #[cfg_attr(target_os = "macos", path = "darwin.rs")]
                #[cfg_attr(target_os = "linux", path = "../other/linux.rs")]
                mod platform;
                #[cfg(not(feature = "images"))]
                mod tests {
                    /// Text about the test.
                    #[tokio::test]
                    #[ignore = "slow; shows image.inspect on any; refuses image.expand on any"]
                    async fn both() {}
                    #[test]
                    fn quick() {}
                    fn helper() {}
                }
                "#,
            ),
            ("src/inspect.rs", "mod tests { mod deeper; }"),
            (
                "src/inspect/tests/deeper.rs",
                r#"
                #[test]
                #[ignore = "needs a fixture; shows image.inspect on any"]
                fn probe() {}
                #[test]
                #[ignore]
                fn unlinked() {}
                "#,
            ),
            (
                "src/darwin.rs",
                r#"
                #[test]
                #[ignore = "needs a Mac; shows image.inspect on any"]
                fn native() {}
                #[cfg(not(target_os = "macos"))]
                #[test]
                #[ignore = "never"]
                fn never() {}
                "#,
            ),
            (
                "other/linux.rs",
                r#"
                #[test]
                #[cfg(feature = "late")]
                #[ignore = "slow; shows image.inspect on any"]
                fn plain() {}
                "#,
            ),
        ])?;
        assert_eq!(
            tests.unmapped,
            [
                "worker::platform::never",
                "worker::inspect::tests::deeper::unlinked"
            ]
        );
        let found: Vec<_> = tests
            .cases
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str(), c.variant.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("package", "inspect::tests::deeper::probe", "images"),
                ("proxy", "platform::native", ""),
                ("package", "platform::plain", "late"),
                ("package", "tests::both", ""),
            ]
        );
        assert_eq!(tests.cases[3].shows, ["image.inspect"]);
        assert_eq!(tests.cases[3].refuses, ["image.expand"]);
        Ok(())
    }

    #[test]
    fn a_module_can_have_another_file_on_one_system() -> Result<()> {
        let test = "#[test]\n#[ignore = \"slow; shows vm.start on any\"]\nfn ";
        let host = "#[cfg_attr(target_os = \"macos\", path = \"mac.rs\")]\nmod host;";
        let tests = links(&[
            ("src/lib.rs", host),
            ("src/mac.rs", &format!("{test}native() {{}}")),
            ("src/host.rs", &format!("{test}plain() {{}}")),
        ])?;
        let mut found: Vec<_> = tests.cases.iter().map(|c| (&*c.name, &*c.kind)).collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [("host::native", "proxy"), ("host::plain", "package")]
        );
        Ok(())
    }

    #[test]
    fn a_helper_process_is_not_a_scenario() -> Result<()> {
        let helper = "#[test]\n#[ignore = \"only started as the late child\"]\nfn child() {}";
        let tests = links(&[("src/lib.rs", helper)])?;
        assert!(tests.cases.is_empty() && tests.unmapped.is_empty());
        let linked = helper.replace("child\"", "child; shows vm.start on any\"");
        assert!(links(&[("src/lib.rs", &linked)]).is_err());
        Ok(())
    }

    fn error(files: &[(&str, &str)]) -> String {
        links(files).map_or_else(|error| format!("{error:#}"), |_| String::new())
    }

    #[test]
    fn a_link_that_leads_to_no_test_is_an_error() {
        let test = "#[test]\n#[ignore = \"slow; shows vm.start on any\"]\nfn starts() {}\n";
        assert_eq!(error(&[("src/lib.rs", test)]), "");
        let bare = "#[test]\n#[ignore]\nfn starts() {}\n";
        let sometimes = "#[test]\n#[cfg_attr(miri, ignore)]\nfn starts() {}\n";
        for (text, line) in [
            (format!("cases! {{\n{test}}}"), 3),
            (format!("cases! {{\n{bare}}}"), 3),
            (format!("fn a() {{\n{bare}}}"), 3),
            (sometimes.to_owned(), 2),
        ] {
            let found = error(&[("src/lib.rs", &text)]);
            let place = format!("crates/worker/src/lib.rs:{line}: ");
            assert!(found.contains(&place), "{text}: {found}");
            assert!(found.contains("cannot tell what this"), "{found}");
        }
        let lost = error(&[("src/lib.rs", ""), ("src/lost.rs", test)]);
        assert!(lost.contains("crates/worker/src/lost.rs has links"));
        let typo = error(&[("src/lib.rs", &test.replace("on any", "at any"))]);
        assert!(typo.contains("crates/worker/src/lib.rs:2: expected 'on <target>'"));
    }

    #[test]
    fn a_claim_needs_a_system_that_the_runner_knows() {
        for condition in ["not(target_os = \"macos\")", "target_os = \"freebsd\""] {
            let test = "#[ignore = \"slow; shows vm.start on any\"]\n#[test]\nfn starts() {}";
            let test = format!("#[cfg(all(test, {condition}))]\nmod tests {{\n{test}\n}}");
            let found = error(&[("src/lib.rs", &test)]);
            assert!(
                found.contains("lib.rs:3: cannot tell which systems have a test"),
                "{found}"
            );
        }
        let suite = |suite: &str, system: &str| {
            let module = Module {
                e2e: Some(suite.into()),
                systems: [system.into()].into(),
                ..Module::default()
            };
            module.case("starts", &[]).is_ok()
        };
        assert!(suite("macos", "macos") && suite("disk", "linux"));
        assert!(!suite("disk", "macos") && !suite("macos", "linux"));
    }
}
