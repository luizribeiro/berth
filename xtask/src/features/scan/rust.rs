use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZero,
    path::Path,
    sync::{Mutex, OnceLock, PoisonError},
    thread,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cargo_metadata::{MetadataCommand, TargetKind};
use proc_macro2::{LineColumn, TokenStream, TokenTree};
use syn::{
    Attribute, Fields, ImplItem, Item, Lit, Type, ext::IdentExt as _, spanned::Spanned as _,
};

use super::{
    Anchor, Links, STRAY, claims, files, is_claim, is_key,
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
        file.gate(&attrs)?;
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
                for module in module.module(item)? {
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
                        // Another test starts it by name, and alone it shows nothing.
                        is_helper |= text.starts_with("only started ");
                        clauses.extend(text.split_once(';').map(|(_, clauses)| clauses.into()));
                    }
                }
                place.get_or_insert(at);
            }
        }
        let suite = module.e2e.as_ref().unwrap_or(&module.package);
        let test = format!("{suite}::{}{name}", module.name);
        if is_slow {
            self.links.ignored.insert(test.clone());
        }
        if clauses.is_empty() {
            if is_slow && !is_helper {
                self.links.unmapped.push(test);
            }
            return Ok(());
        }
        let place = place.unwrap_or_default();
        ensure!(!is_helper, "{place}: a helper process is not a scenario");
        let case = module.case(name, attributes, is_slow);
        let found = case.and_then(|mut case| {
            case.place.clone_from(&place);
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
        let quick = &tests.cases[5];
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
}
