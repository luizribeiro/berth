use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZero,
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    thread,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cargo_metadata::{MetadataCommand, TargetKind};
use proc_macro2::{LineColumn, TokenStream, TokenTree};
use syn::{
    Attribute, Fields, ImplItem, Item, Lit, Type, ext::IdentExt as _, spanned::Spanned as _,
};

use super::{
    Anchor, Binary, Kind, Links, STRAY, claims, files, is_claim, is_key,
    module::{Module, value},
    resembles_link, strays,
};

/// Each `ignore`, claim and feature key in an attribute, with the word in front of the text.
type Marks = BTreeMap<LineColumn, (String, String)>;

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
                let at = name.span().start();
                let name = name.unraw().to_string();
                if name == "ignore" {
                    found.insert(at, (name.clone(), String::new()));
                }
                word = Some(name);
            }
            TokenTree::Literal(literal) => {
                let at = literal.span().start();
                if let Some(word) = &word
                    && let Lit::Str(text) = Lit::new(literal)
                {
                    let text = text.value();
                    if match word.as_str() {
                        "alias" => is_key(&text),
                        "doc" => is_claim(&text),
                        word => word == "ignore",
                    } {
                        found.insert(at, (word.clone(), text));
                    }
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

/// Whether a string is on a line. The text of a documentation comment is a string without quotes.
fn has_string(tokens: TokenStream, line: usize) -> bool {
    tokens.into_iter().any(|token| match token {
        TokenTree::Group(group) => has_string(group.stream(), line),
        TokenTree::Literal(literal) => {
            let span = literal.span();
            let is_comment = || span.source_text().is_some_and(|text| text.starts_with('/'));
            (span.start().line..=span.end().line).contains(&line) && !is_comment()
        }
        _ => false,
    })
}

/// Whether a file could have a mark, a stray line or a module. It can say yes for a file that has
/// none of them, but never no for one that has: the text has every identifier as it is, also a raw
/// one, and only these escapes can spell a claim that the text does not have.
fn may_matter(text: &str) -> bool {
    let has = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
    let is_part_of_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    has(&["ignore", "alias", "shows ", "refuses "])
        || (text.contains("doc") && has(&["\\x", "\\u", "\\\n", "\\\r"]))
        || text
            .split(|c| !is_part_of_word(c))
            .any(|word| word == "mod")
        || !strays(text, "///", &BTreeSet::new()).is_empty()
}

/// Whether any tokens can declare a module.
fn has_mod(tokens: TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        TokenTree::Group(group) => has_mod(group.stream()),
        TokenTree::Ident(name) => name == "mod",
        _ => false,
    })
}

/// Reads a file relative to `root`. Nothing if its text shows that the scan has no use for it.
fn read_tokens(root: &Path, path: &Path) -> Result<Option<(TokenStream, Marks)>> {
    let text = fs::read_to_string(root.join(path))?;
    if !may_matter(&text) {
        return Ok(None);
    }
    let tokens: TokenStream = text.parse().map_err(|error| anyhow!("{error}"))?;
    let mut found = Marks::new();
    marks(tokens.clone(), None, &mut found);
    let lines = found.keys().map(|at| at.line).collect();
    for line in strays(&text, "///", &lines) {
        ensure!(
            has_string(tokens.clone(), line),
            "{}:{line}: {STRAY}",
            path.display()
        );
    }
    Ok(Some((tokens, found)))
}

/// The parts of an item that can have a mark, with their names.
fn parts(item: &Item) -> Vec<(String, &[Attribute])> {
    fn fields<'a>(name: &str, fields: &'a Fields) -> Vec<(String, &'a [Attribute])> {
        let named = fields.iter().filter_map(|field| {
            let part = field.ident.as_ref()?;
            Some((format!("{name}::{part}"), &*field.attrs))
        });
        named.collect()
    }
    let mut parts = Vec::new();
    match item {
        Item::Const(item) => parts.push((item.ident.to_string(), &*item.attrs)),
        Item::Fn(item) => parts.push((item.sig.ident.to_string(), &item.attrs)),
        Item::Struct(item) => {
            let name = item.ident.to_string();
            parts = fields(&name, &item.fields);
            parts.push((name, &item.attrs));
        }
        Item::Enum(item) => {
            parts.push((item.ident.to_string(), &item.attrs));
            for variant in &item.variants {
                let name = format!("{}::{}", item.ident, variant.ident);
                parts.extend(fields(&name, &variant.fields));
                parts.push((name, &variant.attrs));
            }
        }
        Item::Impl(item) => {
            let owner = match &*item.self_ty {
                Type::Path(owner) => owner.path.segments.last().map(|s| s.ident.to_string()),
                _ => None,
            };
            for part in &item.items {
                if let (Some(owner), ImplItem::Fn(function)) = (&owner, part) {
                    let name = format!("{owner}::{}", function.sig.ident);
                    parts.push((name, &function.attrs));
                }
            }
        }
        _ => {}
    }
    parts
}

/// The first sentence of the documentation.
fn sentence(attributes: &[Attribute]) -> Option<String> {
    let lines = attributes.iter().filter_map(|a| value(&a.meta, "doc"));
    let lines = lines.map(|line| line.trim().to_owned());
    let text = Vec::from_iter(lines.take_while(|line| !line.is_empty())).join(" ");
    let end = text.find(". ").map_or(text.len(), |end| end + 1);
    (!text.is_empty()).then(|| text[..end].to_owned())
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
        let read = read_tokens(self.root, &file.path)?;
        // Without marks, only the modules of a file can lead to more of them.
        let read = read.filter(|(tokens, marks)| !marks.is_empty() || has_mod(tokens.clone()));
        let Some((tokens, mut marks)) = read else {
            self.links.files.insert(file.path);
            return Ok(());
        };
        let syn::File { attrs, items, .. } = syn::parse2(tokens)?;
        file.gate(&attrs);
        self.module(&file, &items, &mut marks)?;
        // Other documentation can have a line that begins with one of the words.
        marks.retain(|_, (word, text)| word != "doc" || resembles_link(text));
        if let Some((at, (word, _))) = marks.first_key_value() {
            let place = file.place(*at);
            bail!("{place}: cannot tell what this {word} belongs to");
        }
        self.links.files.insert(file.path);
        Ok(())
    }

    fn module(&mut self, module: &Module, items: &[Item], marks: &mut Marks) -> Result<()> {
        for item in items {
            for (name, attributes) in parts(item) {
                self.part(module, &name, attributes, marks)?;
            }
            if let Item::Mod(item) = item {
                for module in module.module(item) {
                    match &item.content {
                        Some((_, items)) => self.module(&module, items, marks)?,
                        None => self.files.push(module),
                    }
                }
            }
        }
        Ok(())
    }

    /// Takes the marks of an item.
    fn part(
        &mut self,
        module: &Module,
        name: &str,
        attributes: &[Attribute],
        marks: &mut Marks,
    ) -> Result<()> {
        let is_test = |a: &Attribute| a.path().segments.last().is_some_and(|s| s.ident == "test");
        let is_test = attributes.iter().any(is_test);
        let mut place = None;
        let mut clauses = Vec::new();
        let mut needs_env = Vec::new();
        let (mut is_slow, mut is_helper) = (false, false);
        for attribute in attributes {
            // `cfg_attr` can leave out what it has.
            if !attribute.path().is_ident("doc") && !attribute.path().is_ident("ignore") {
                continue;
            }
            let span = attribute.span();
            let own = |_: &_, (word, _): &mut (String, _)| is_test || word == "alias";
            for (at, (word, text)) in marks.extract_if(span.start()..span.end(), own) {
                let at = module.place(at);
                match word.as_str() {
                    "alias" => {
                        let anchor = Anchor {
                            place: at,
                            file: module.path.clone(),
                            item: Some(name.into()),
                            description: sentence(attributes),
                        };
                        self.links.keys.push((text, anchor));
                        continue;
                    }
                    "doc" => clauses.push(text),
                    _ => {
                        is_slow = true;
                        if let Some((reason, claims)) = text.split_once(';') {
                            needs_env.extend(
                                reason
                                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                                    .filter(|word| word.starts_with("ROOST_"))
                                    .map(str::to_owned),
                            );
                            clauses.push(claims.into());
                        }
                        // Another test starts it by name, and alone it shows nothing.
                        is_helper |= text.starts_with("only started ");
                    }
                }
                place.get_or_insert(at);
            }
        }
        if is_slow {
            let binary = module.binary.as_ref().map(Binary::id);
            let test = (binary.unwrap_or_default(), format!("{}{name}", module.name));
            self.links.ignored.insert(test);
        }
        if clauses.is_empty() {
            if is_slow && !is_helper {
                let suite = module.e2e.as_ref().unwrap_or(&module.package);
                let test = format!("{suite}::{}{name}", module.name);
                self.links.unmapped.push(test);
            }
            return Ok(());
        }
        let place = place.unwrap_or_default();
        ensure!(!is_helper, "{place}: a helper process is not a scenario");
        let case = module.case(name, attributes, is_slow);
        let found = case.and_then(|mut case| {
            case.place.clone_from(&place);
            case.needs_env = needs_env;
            claims(&case, &clauses.join(";"))
        });
        self.links.cases.extend(found.context(place)?);
        Ok(())
    }
}

/// Reads all that `targets` compile.
fn scan(root: &Path, targets: Vec<Module>) -> Result<Links> {
    let root = &root.canonicalize()?;
    let results = Vec::from_iter(targets.iter().map(|_| OnceLock::new()));
    let queue = Mutex::new(targets.into_iter().zip(&results));
    let work = || {
        loop {
            // The lock must not be held during a scan, so it ends with this statement.
            let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
            let Some((target, result)) = next else {
                break;
            };
            let scan = Scan {
                root,
                files: vec![target],
                links: Links::default(),
            };
            // Each target comes out of the queue once, so its result is not set yet.
            let _ = result.set(scan.run());
        }
    };
    let workers = thread::available_parallelism().map_or(1, NonZero::get);
    thread::scope(|scope| {
        let start = |_| scope.spawn(work);
        for worker in Vec::from_iter((0..workers.min(results.len())).map(start)) {
            // A panic leaves its target without a result.
            drop(worker.join());
        }
    });
    // The queue borrows the results.
    drop(queue);
    let mut links = Links::default();
    for result in results {
        let found = result.into_inner().context("a scan panicked")??;
        links.cases.extend(found.cases);
        links.unmapped.extend(found.unmapped);
        links.ignored.extend(found.ignored);
        links.keys.extend(found.keys);
        links.files.extend(found.files);
    }
    for path in files(root, "crates", "rs")? {
        ensure!(
            links.files.contains(&path)
                || read_tokens(root, &path)?.is_none_or(|(_, marks)| marks.is_empty()),
            "{} has links, but no crate compiles it",
            path.display()
        );
    }
    Ok(links)
}

/// Whether a target runs without the `#[test]` functions in it. The metadata do not say.
fn has_own_harness(manifest: &toml::Table, kind: Kind, name: &str) -> bool {
    let key = match kind {
        Kind::Lib => "lib",
        Kind::Bin => "bin",
        Kind::Test => "test",
        Kind::Example => "example",
        Kind::Bench => "bench",
    };
    let targets = manifest.get(key).map(|targets| match targets {
        toml::Value::Array(targets) => &targets[..],
        target => std::slice::from_ref(target),
    });
    let mut targets = targets.into_iter().flatten();
    targets.any(|target| {
        let is_named = |own: &toml::Value| own.as_str() == Some(name);
        let is_it = kind == Kind::Lib || target.get("name").is_some_and(is_named);
        is_it && target.get("harness").and_then(toml::Value::as_bool) == Some(false)
    })
}

pub(super) fn read(root: &Path) -> Result<Links> {
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()?;
    let mut targets = Vec::new();
    for package in &metadata.packages {
        let name = package.name.to_string();
        // Each nextest invocation selects one package. Unrelated workspace members can request
        // extra features that this build does not have.
        let mut features = package.features.clone();
        // Strong forwarding enables an optional dependency's implicit feature. Weak forwarding
        // (`dep?/feature`) and a required dependency with the same name as a feature do not.
        let optional = package.dependencies.iter().filter(|dep| dep.optional);
        let optional: BTreeSet<_> = optional
            .map(|dep| dep.rename.as_deref().unwrap_or(&dep.name))
            .collect();
        for next in features.values_mut().flatten() {
            if let Some((dependency, _)) = next.split_once('/')
                && optional.contains(dependency)
                && package.features.contains_key(dependency)
            {
                next.truncate(dependency.len());
            }
        }
        let turns_on = Arc::new(features);
        let manifest: toml::Table = fs::read_to_string(&package.manifest_path)?.parse()?;
        for target in &package.targets {
            let kind = match target.kind.first() {
                Some(TargetKind::CustomBuild) => continue,
                Some(TargetKind::Bin) => Kind::Bin,
                Some(TargetKind::Test) => Kind::Test,
                Some(TargetKind::Example) => Kind::Example,
                Some(TargetKind::Bench) => Kind::Bench,
                _ => Kind::Lib,
            };
            let suite = name == "roost-e2e" && kind == Kind::Test;
            let binary = Binary {
                package: name.clone(),
                kind,
                name: target.name.clone(),
            };
            // A feature of a dependency can turn on more, which `Module::features` cannot say.
            let foreign = target.required_features.iter().filter(|f| f.contains('/'));
            let mut unclear = BTreeSet::from_iter(foreign.cloned());
            if has_own_harness(&manifest, kind, &target.name) {
                unclear.insert("the harness of Rust".into());
            }
            let module = Module {
                package: name.clone(),
                binary: Some(binary),
                e2e: suite.then(|| target.name.clone()),
                features: target.required_features.iter().cloned().collect(),
                turns_on: turns_on.clone(),
                unclear,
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
                    /// shows image.inspect on any
                    /// refuses image.expand on any
                    #[tokio::test]
                    async fn quick() {}
                    /// refuses to be a test.
                    fn helper() {}
                }
                "#,
            ),
            ("src/inspect.rs", "mod tests { mod deeper; }"),
            (
                "src/inspect/tests/deeper.rs",
                r#"
                #[test]
                #[ignore = "needs ROOST_FIXTURE, and a disk in ROOST_DISK; shows image.inspect on any"]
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
                /// shows image.inspect on any
                #[test]
                fn quick_native() {}
                #[cfg(not(target_os = "macos"))]
                #[test]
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
                /** shows image.inspect on any */
                #[test]
                fn quick_plain() {}
                "#,
            ),
        ])?;
        assert_eq!(tests.unmapped, ["worker::inspect::tests::deeper::unlinked"]);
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
                ("macos-test", "platform::quick_native", ""),
                ("linux-test", "platform::quick_plain", ""),
                ("test", "tests::quick", ""),
            ]
        );
        assert_eq!(tests.cases[0].needs_env, ["ROOST_FIXTURE", "ROOST_DISK"]);
        let quick = &tests.cases[5];
        assert!(quick.needs_env.is_empty());
        assert!(quick.without_features.contains("images"));
        assert_eq!(quick.shows, ["image.inspect"]);
        assert_eq!(quick.refuses, ["image.expand"]);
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
    fn a_key_belongs_to_the_item_with_its_alias() -> Result<()> {
        let found = links(&[
            ("src/lib.rs", "mod wire;\n#[path = \"wire.rs\"]\nmod again;"),
            (
                "src/wire.rs",
                r#"
                /// Ends the VMM, whatever
                /// the guest does. It may take long.
                #[doc(alias = "lifecycle.quit")]
                #[doc(alias = "SIGKILL")]
                pub struct Quit {
                    #[doc(alias = "stop.timeout")]
                    after: u32,
                }
                enum Ask {
                    #[doc(alias = "agent.shutdown")]
                    Shutdown {
                        #[doc(alias = "agent.reboot")]
                        reboot: bool,
                    },
                }
                #[doc(hidden, alias = "net.address", alias = "www.example.org.")]
                const GUEST: u8 = 1;
                impl Ask {
                    #[doc(alias("net.dns", "resolver"))]
                    fn names() {}
                }
                "#,
            ),
        ])?;
        // Two modules have the file.
        assert_eq!(found.keys.len(), 12);
        let keys = BTreeMap::from_iter(found.keys);
        let items: Vec<_> = keys
            .iter()
            .map(|(key, anchor)| (key.as_str(), anchor.item.as_deref().unwrap_or_default()))
            .collect();
        assert_eq!(
            items,
            [
                ("agent.reboot", "Ask::Shutdown::reboot"),
                ("agent.shutdown", "Ask::Shutdown"),
                ("lifecycle.quit", "Quit"),
                ("net.address", "GUEST"),
                ("net.dns", "Ask::names"),
                ("stop.timeout", "Quit::after"),
            ]
        );
        let quit = &keys["lifecycle.quit"];
        assert_eq!(quit.file, Path::new("crates/worker/src/wire.rs"));
        assert_eq!(
            quit.description.as_deref(),
            Some("Ends the VMM, whatever the guest does.")
        );
        assert_eq!(keys["agent.reboot"].description, None);
        Ok(())
    }

    #[test]
    fn a_key_needs_an_item_that_the_scan_can_see() {
        let key = "#[doc(alias = \"vm.expiration\")]\n";
        let declared = format!("{key}fn a() {{}}");
        for hidden in [
            format!("keys! {{\n{key}A => \"a\" }}"),
            format!("fn a() {{\n{key}fn b() {{}} }}"),
            "\n#[cfg_attr(test, doc(alias = \"vm.expiration\"))]\nfn a() {}".to_owned(),
        ] {
            let found = error(&[("src/lib.rs", &hidden)]);
            assert!(
                found.contains("lib.rs:2: cannot tell what this alias"),
                "{found}"
            );
        }
        let lost = error(&[("src/lib.rs", ""), ("src/lost.rs", &declared)]);
        assert!(lost.contains("src/lost.rs has links"), "{lost}");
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
            ("/// shows vm.start on any\nfn helper() {}".to_owned(), 1),
            ("//! refuses vm.start on any".to_owned(), 1),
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
    fn a_claim_with_a_mistake_is_an_error() {
        let error = |comment: &str| {
            let test = format!("{comment}\n#[test]\nfn starts() {{}}");
            error(&[("src/lib.rs", &test)])
        };
        for comment in [
            "// shows vm.start on any",
            "/// Shows vm.start on any.",
            "/// show vm.start on any",
            "/// Refuse vm.start on any",
            "/// Text; shows vm.start on kvm-x86_64",
            "/// Text. shows vm.start at any",
            "/** Text.\nshows vm.start on any */",
            "/// shows vm.stop on any\n/// Text",
            "/// shows vm.start on kvm-x86_64\n/// hvf-arm64",
        ] {
            let line = comment.lines().count();
            let found = error(comment);
            assert!(
                found.contains(&format!("lib.rs:{line}: this reads like a link")),
                "{found}"
            );
        }
        for comment in [
            "/// shows vm.start on any\n///\n/// Text",
            "/** shows vm.start on any */",
            "/// What it shows on the screen.",
            "const A: &str = \"\n// shows vm.start on any\n\";",
        ] {
            assert_eq!(error(comment), "");
        }
    }

    #[test]
    fn a_mark_is_found_however_it_is_spelled() -> Result<()> {
        for claim in [
            r#"#[doc = "\x73hows vm.start on any"]"#,
            r#"#[doc = "\u{73}hows vm.start on any"]"#,
            "#[doc = \"sh\\\n    ows vm.start on any\"]",
            r#"#[doc = "shows\x20vm.start on any"]"#,
            r##"#[doc = r#"shows vm.start on any"#]"##,
            "/** shows vm.start on any */",
            "#[doc = \"sh\\\r\n    ows vm.start on any\"]\r",
        ] {
            let test = format!("{claim}\n#[test]\nfn starts() {{}}");
            let found = links(&[("src/lib.rs", &test)])?;
            assert_eq!(found.cases.len(), 1, "{claim}");
        }
        for hidden in [
            r#"cases! { #[doc = "\x73hows vm.start on any"] }"#,
            "cases! { /** shows vm.start on any */ }",
            "cases! { /*! refuses vm.start on any */ }",
            "macro_rules! cases { () => { #[ignore] fn a() {} } }",
            r#"cases! { #[doc(alias = r"vm.start")] }"#,
            r#"cases! { #[doc(r#alias = "vm.start")] }"#,
            "#[r#doc = \"shows vm.start on any\"]\n#[test]\nfn a() {}",
            "#[r#ignore = \"slow; shows vm.start on any\"]\n#[test]\nfn a() {}",
        ] {
            let found = error(&[("src/lib.rs", hidden)]);
            assert!(found.contains("cannot tell what this"), "{hidden}: {found}");
        }
        Ok(())
    }

    #[test]
    fn the_order_of_the_targets_does_not_depend_on_the_workers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let sources = root.path().join("crates/worker/src");
        fs::create_dir_all(&sources)?;
        let count = 2 * thread::available_parallelism()?.get() + 1;
        // Another worker is done with the last targets long before this one with the first.
        let filler = |index| "fn filler() {}\n".repeat(if index == 0 { 5000 } else { 0 });
        let write = |index: usize, text: &str| {
            let text = format!("{}{text}", filler(index));
            fs::write(sources.join(format!("t{index}.rs")), text)
        };
        for index in 0..count {
            let test = format!("/// shows vm.start on any\n#[test]\nfn t{index}() {{}}");
            write(index, &test)?;
        }
        let read = || {
            let files = (0..count).map(|index| sources.join(format!("t{index}.rs")));
            let targets = files.map(|file| Module::default().file(file, true));
            scan(root.path(), targets.collect())
        };
        let names = read()?.cases.into_iter().map(|case| case.name);
        let expected = (0..count).map(|index| format!("t{index}"));
        assert_eq!(Vec::from_iter(names), Vec::from_iter(expected));

        for index in [0, count - 1] {
            write(index, "/// shows vm.start on any\nfn helper() {}")?;
        }
        let first = read().map_or_else(|error| format!("{error:#}"), |_| String::new());
        assert!(
            first.contains("cannot scan crates/worker/src/t0.rs"),
            "{first}"
        );
        Ok(())
    }

    #[test]
    fn no_file_of_the_workspace_is_skipped_with_a_mark() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut skipped = 0;
        for path in files(&root, "crates", "rs")? {
            let text = fs::read_to_string(root.join(&path))?;
            if may_matter(&text) {
                continue;
            }
            skipped += 1;
            let tokens: TokenStream = text.parse().map_err(|error| anyhow!("{error}"))?;
            let mut found = Marks::new();
            marks(tokens.clone(), None, &mut found);
            assert!(found.is_empty() && !has_mod(tokens), "{}", path.display());
        }
        assert!(skipped > 0);
        Ok(())
    }

    #[test]
    fn a_file_without_marks_or_modules_needs_no_parse() -> Result<()> {
        for text in ["fn a() {}", "const MODEL: &str = \"\\x41\";", "fn {"] {
            assert!(!may_matter(text), "{text}");
        }
        // Neither of the last two is valid Rust, so a parse of them would fail.
        for leaf in ["fn a() {}", "fn {", "// ignore\nfn"] {
            let found = links(&[("src/lib.rs", "mod leaf;"), ("src/leaf.rs", leaf)])?;
            assert_eq!(found.files.len(), 2, "{leaf}");
        }
        let stray = error(&[
            ("src/lib.rs", "mod leaf;"),
            ("src/leaf.rs", "// Shows vm.start on any"),
        ]);
        assert!(
            stray.contains("leaf.rs:1: this reads like a link"),
            "{stray}"
        );
        Ok(())
    }

    #[test]
    fn a_claim_needs_a_system_that_the_runner_knows() {
        for condition in ["not(target_os = \"macos\")", "target_os = \"freebsd\""] {
            for test in [
                "/// shows vm.start on any\n#[test]\nfn starts() {}",
                "#[ignore = \"slow; shows vm.start on any\"]\n#[test]\nfn starts() {}",
            ] {
                let test = format!("#[cfg(all(test, {condition}))]\nmod tests {{\n{test}\n}}");
                let found = error(&[("src/lib.rs", &test)]);
                assert!(
                    found.contains("lib.rs:3: cannot tell which systems have a test"),
                    "{found}"
                );
            }
        }
        let suite = |suite: &str, system: &str| {
            let module = Module {
                e2e: Some(suite.into()),
                systems: [system.into()].into(),
                ..Module::default()
            };
            module.case("starts", &[], true).is_ok()
        };
        assert!(suite("macos", "macos") && suite("disk", "linux"));
        assert!(!suite("disk", "macos") && !suite("macos", "linux"));
    }

    #[test]
    fn a_claim_has_the_conditions_of_its_build() -> Result<()> {
        for (condition, variant, arch) in [
            ("unix", "", None),
            ("any(test, feature = \"late\")", "", None),
            ("any(windows, feature = \"late\")", "late", None),
            ("not(any(feature = \"late\", windows))", "", None),
            ("target_arch = \"aarch64\"", "", Some("aarch64")),
            (
                "all(unix, not(not(target_arch = \"x86_64\")))",
                "",
                Some("x86_64"),
            ),
        ] {
            let test = "/// shows vm.start on any\n#[test]\nfn starts() {}";
            for text in [
                format!("#![cfg({condition})]\n{test}"),
                format!("#[cfg({condition})]\nmod tests {{\n{test}\n}}"),
                format!("#[cfg({condition})]\n{test}"),
            ] {
                let found = links(&[("src/lib.rs", &text)])?;
                let case = found.cases.first().context(text)?;
                assert_eq!(case.kind, "test");
                assert_eq!(case.variant, variant, "{condition}");
                assert_eq!(case.needs_host_arch.as_deref(), arch, "{condition}");
            }
        }
        Ok(())
    }

    #[test]
    fn only_a_claim_needs_conditions_that_the_runner_can_meet() {
        for (gate, reason) in [
            ("cfg(debug_assertions)", "cannot ensure debug_assertions"),
            (
                "cfg(any(feature = \"a\", feature = \"b\"))",
                "cannot ensure any(",
            ),
            ("cfg(not(all(unix, miri)))", "cannot ensure not(miri)"),
            ("cfg(generated)", "cannot ensure generated"),
            (
                "cfg(not(target_arch = \"x86_64\"))",
                "cannot ensure not(target_arch = \"x86_64\")",
            ),
            ("cfg(windows)", "cannot ensure windows"),
            ("cfg(all(unix, not(test)))", "cannot ensure all("),
            ("cfg_attr(miri, cfg(unix))", "cannot ensure cfg_attr("),
            ("cfg(target_arch = \"wasm32\")", "no host of the runner"),
            (
                "cfg(all(target_arch = \"aarch64\", target_arch = \"x86_64\"))",
                "no host of the runner",
            ),
            (
                "cfg(all(target_os = \"linux\", target_os = \"macos\"))",
                "cannot tell which systems",
            ),
            (
                "cfg(all(feature = \"a\", not(feature = \"a\")))",
                "cannot be without the feature a",
            ),
        ] {
            let claim = "/// shows vm.start on any\n";
            let test = "#[test]\nfn starts() {}";
            for (before, after) in [
                (format!("#![{gate}]\n"), ""),
                (format!("#[{gate}]\nmod tests {{\n"), "\n}"),
                (format!("#[{gate}]\n"), ""),
            ] {
                let found = error(&[("src/lib.rs", &format!("{before}{claim}{test}{after}"))]);
                let line = before.lines().count() + 1;
                assert!(found.contains(&format!("lib.rs:{line}: ")), "{found}");
                assert!(found.contains(reason), "{gate}: {found}");
                let unclaimed = format!("{before}{test}{after}");
                assert_eq!(error(&[("src/lib.rs", &unclaimed)]), "");
            }
        }
    }

    #[test]
    fn each_file_of_a_module_has_its_own_conditions() -> Result<()> {
        let claimed = "/// shows vm.start on any\n#[test]\nfn starts() {}";
        let host = |condition: &str| {
            links(&[
                (
                    "src/lib.rs",
                    &format!("#[cfg_attr({condition}, path = \"other.rs\")]\nmod host;"),
                ),
                ("src/other.rs", claimed),
                ("src/host.rs", claimed),
            ])
        };
        let mut found = host("target_arch = \"aarch64\"")?.cases;
        found.sort();
        let archs = Vec::from_iter(found.iter().map(|c| c.needs_host_arch.as_deref()));
        assert_eq!(archs, [Some("aarch64"), Some("x86_64")]);
        let mut found = host("target_os = \"macos\"")?.cases;
        found.sort();
        let kinds = Vec::from_iter(found.iter().map(|c| c.kind.as_str()));
        assert_eq!(kinds, ["linux-test", "macos-test"]);
        let found = host("feature = \"late\"")?.cases;
        assert_eq!(found.len(), 2);
        assert!(host("miri").is_err());
        Ok(())
    }

    #[test]
    fn only_the_first_path_of_a_module_counts() -> Result<()> {
        let claimed = "/// shows vm.start on any\n#[test]\nfn starts() {}";
        let host = |paths: &str| {
            links(&[
                ("src/lib.rs", &format!("{paths}\nmod host;")),
                ("src/arm.rs", "#[test]\nfn starts() {}"),
                ("src/generic.rs", claimed),
            ])
        };
        let arm = "#[cfg_attr(target_arch = \"aarch64\", path = \"arm.rs\")]";
        for generic in [
            "#[path = \"generic.rs\"]",
            "#[cfg_attr(target_os = \"macos\", path = \"generic.rs\")]",
        ] {
            let found = host(&format!("{arm}\n{generic}"))?.cases;
            assert_eq!(found[0].needs_host_arch.as_deref(), Some("x86_64"));
        }
        let never = host(&format!(
            "#[path = \"arm.rs\"]\n{arm}\n#[path = \"generic.rs\"]"
        ));
        let never = never.map_or_else(|error| error.to_string(), |_| String::new());
        assert!(never.contains("generic.rs has links"), "{never}");
        Ok(())
    }

    #[test]
    fn a_condition_can_have_a_raw_name() -> Result<()> {
        let test = "/// shows vm.start on any\n#[test]\nfn starts() {}";
        for gate in [
            "#[r#cfg(target_arch = \"aarch64\")]",
            "#[cfg(r#target_arch = \"aarch64\")]",
        ] {
            let found = links(&[("src/lib.rs", &format!("{gate}\n{test}"))])?;
            let arch = found.cases[0].needs_host_arch.as_deref();
            assert_eq!(arch, Some("aarch64"), "{gate}");
        }
        let hidden = format!("#[cfg_attr(miri, r#cfg(unix))]\n{test}");
        assert!(error(&[("src/lib.rs", &hidden)]).contains("cannot ensure"));
        Ok(())
    }

    fn without_late(worker: &str, helper: &str) -> Result<Links> {
        let root = tempfile::tempdir()?;
        let package = |name: &str| format!("[package]\nname = \"{name}\"\nedition = \"2024\"\n");
        let test = |gate: &str| format!("#[cfg({gate})]\n#[test]\nfn starts() {{}}\n");
        let claimed = format!(
            "/// shows vm.start on any\n{}{}",
            test("not(feature = \"late\")"),
            test("feature = \"late\"")
        );
        for (path, text) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"",
            ),
            (
                "crates/worker/Cargo.toml",
                &format!("{}{worker}", package("worker")),
            ),
            ("crates/worker/src/lib.rs", &claimed),
            (
                "crates/helper/Cargo.toml",
                &format!("{}{helper}", package("helper")),
            ),
            ("crates/helper/src/lib.rs", ""),
        ] {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().context("no directory")?)?;
            fs::write(path, text)?;
        }
        read(root.path())
    }

    #[test]
    fn a_claim_needs_a_target_that_the_runner_can_build_as_it_is() -> Result<()> {
        let target = "[[test]]\nname = \"slow\"\npath = \"src/lib.rs\"\n";
        for (more, reason) in [
            ("harness = false", "cannot ensure the harness of Rust"),
            (
                "required-features = [\"late/more\"]\n[dependencies]\nlate = { path = \"../helper\", package = \"helper\", optional = true }",
                "cannot ensure late/more",
            ),
        ] {
            let found = without_late(&format!("{target}{more}"), "[features]\nmore = []");
            let found = found.map_or_else(|error| format!("{error:#}"), |_| String::new());
            assert!(found.contains(reason), "{found}");
        }
        assert_eq!(without_late(target, "")?.cases.len(), 2);
        Ok(())
    }

    #[test]
    fn a_claim_cannot_be_below_an_inline_module_with_a_path() {
        let test = "#[test]\nfn starts() {}";
        let claimed = format!("/// shows vm.start on any\n{test}");
        for path in [
            "#[path = \"arm\"]",
            "#[cfg_attr(target_arch = \"aarch64\", path = \"arm\")]",
        ] {
            let host = format!("{path}\nmod host {{ mod cases; }}");
            let scan = |usual| {
                error(&[
                    ("src/lib.rs", &host),
                    ("src/arm/cases.rs", test),
                    ("src/host/cases.rs", usual),
                ])
            };
            let found = scan(&claimed);
            assert!(found.contains("the runner cannot ensure"), "{found}");
            assert_eq!(scan(test), "");
        }
    }

    #[test]
    fn forwarding_a_feature_can_enable_an_optional_dependency() -> Result<()> {
        let scan = |forward: &str, optional: bool| {
            let local = if optional { "" } else { "late = []" };
            let worker = format!(
                r#"[dependencies]
                late = {{ path = "../helper", package = "helper", optional = {optional} }}
                [features]
                {local}
                default = ["{forward}"]
                "#
            );
            without_late(&worker, "[features]\nmore = []")
        };
        let found =
            scan("late/more", true).map_or_else(|error| format!("{error:#}"), |_| String::new());
        assert!(
            found.contains("cannot be without the feature late"),
            "{found}"
        );
        assert_eq!(scan("late?/more", true)?.cases.len(), 1);
        assert_eq!(scan("late/more", false)?.cases.len(), 1);
        Ok(())
    }

    #[test]
    fn a_test_without_a_feature_needs_a_build_without_it() {
        let lists = |lists: &[(&str, &str)]| {
            let lists = lists.iter();
            lists
                .map(|(name, more)| ((*name).to_owned(), vec![(*more).to_owned()]))
                .collect()
        };
        let module = Module {
            features: ["late".into()].into(),
            turns_on: Arc::new(lists(&[
                ("default", "base"),
                ("late", "later"),
                ("later", "latest"),
                ("other", "dep:other"),
            ])),
            ..Module::default()
        };
        let case = |without: &str| {
            let mut module = module.clone();
            module.without.insert(without.into());
            module.case("starts", &[], false).is_ok()
        };
        assert!(case("other") && case("unknown"));
        assert!(!case("base") && !case("late") && !case("latest"));
    }
}
