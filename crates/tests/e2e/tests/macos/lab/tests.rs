use super::*;
use std::{
    cell::{Cell, RefCell},
    os::unix::{fs::symlink, process::ExitStatusExt},
    process::ExitStatus,
};

struct Jobs {
    lab: Lab,
    node: PathBuf,
    live: RefCell<BTreeMap<String, String>>,
    unloaded: RefCell<Vec<String>>,
}

impl Jobs {
    fn new() -> Self {
        let lab = Lab::with_bundle("test", "/unused".into());
        let node = lab.state.join("node.plist");
        let jobs = Self {
            lab,
            node,
            live: RefCell::default(),
            unloaded: RefCell::default(),
        };
        jobs.publish(&jobs.node);
        jobs
    }

    fn worker(&self, name: &str) -> PathBuf {
        self.lab
            .state
            .join("vm/01234567-abcd-4567-89ab-0123456789ab")
            .join(name)
    }

    fn publish(&self, path: &Path) -> String {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let label = self.lab.label(path);
        let mut xml = format!(
            "<plist version=\"1.0\"><dict><key>Label</key><string>{label}</string><key>EnvironmentVariables</key><dict><key>BERTH_MODE</key><string>user</string>"
        );
        for key in KEYS {
            xml.push_str(&format!(
                "<key>{key}</key><string>{}</string>",
                self.lab.env[key]
            ));
        }
        xml.push_str("</dict></dict></plist>");
        fs::write(path, xml).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let target = self.lab.job(path);
        let mut text = format!(
            "{target} = {{\n\tpath = {}\n",
            path.canonicalize().unwrap().display()
        );
        for key in KEYS {
            text.push_str(&format!("\t\t{key} => {}\n", self.lab.env[key]));
        }
        self.live.borrow_mut().insert(target.clone(), text + "}\n");
        target
    }

    fn launch(&self, args: &[&str]) -> Output {
        let mut live = self.live.borrow_mut();
        let (code, text) = match args {
            ["print", target] => match live.get(*target) {
                Some(text) => (0, text.clone()),
                None => (113, String::new()),
            },
            ["bootout", target] => {
                self.unloaded.borrow_mut().push(target.to_string());
                live.remove(*target).unwrap();
                (0, String::new())
            }
            _ => panic!("unexpected launchctl {args:?}"),
        };
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: text.into_bytes(),
            stderr: Vec::new(),
        }
    }

    fn deny(&self) {
        let down = Cell::new(false);
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.lab
                .cleanup_with(true, &|args| self.launch(args), || down.set(true));
        }));
        assert!(result.is_err() && !down.get() && self.unloaded.borrow().is_empty());
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        // Synthetic jobs must disappear before Lab can consult the real launchd domain.
        drop(self.lab.scratch.take());
    }
}

#[test]
fn refuse_foreign_or_ambiguous_live_jobs() {
    for (field, replacement) in [
        ("\tpath = ", "\tpath = /other"),
        ("\tpath = ", "\tpath = /other\n\tpath = "),
        ("XDG_RUNTIME_DIR => ", "XDG_RUNTIME_DIR => /other"),
        (
            "BERTH_INSTANCE => test",
            "BERTH_INSTANCE => test\n\t\tBERTH_INSTANCE => test",
        ),
        ("user/", "gui/"),
    ] {
        let jobs = Jobs::new();
        let target = jobs.lab.job(&jobs.node);
        let text = jobs.live.borrow()[&target].replace(field, replacement);
        jobs.live.borrow_mut().insert(target, text);
        jobs.deny();
    }
}

#[test]
fn refuse_foreign_plist_environment_or_label() {
    let jobs = Jobs::new();
    let xml = fs::read_to_string(&jobs.node).unwrap();
    for bad in [
        xml.replace(">test<", ">another<"),
        xml.replace(">user<", ">system<"),
        xml.replace(
            &jobs.lab.label(&jobs.node),
            &format!("org.berth.vz.{}", "b".repeat(64)),
        ),
    ] {
        fs::write(&jobs.node, bad).unwrap();
        jobs.deny();
    }
}

#[test]
fn refuse_public_or_linked_plists() {
    let jobs = Jobs::new();
    let copy = jobs.node.with_extension("copy");
    fs::set_permissions(&jobs.node, fs::Permissions::from_mode(0o644)).unwrap();
    jobs.deny();
    fs::set_permissions(&jobs.node, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&jobs.node, &copy).unwrap();
    jobs.deny();
    fs::remove_file(&jobs.node).unwrap();
    symlink(copy, &jobs.node).unwrap();
    jobs.deny();
}

#[test]
fn check_all_workers_before_stopping_node() {
    let jobs = Jobs::new();
    let path = jobs.worker("runner.plist");
    jobs.publish(&path);
    let xml = fs::read_to_string(&path).unwrap();
    let label = jobs.lab.label(&jobs.node);
    for bad in [
        xml.replace("01234567-", "12345678-"),
        xml.replace(&label, &format!("org.berth.vz.{}", "a".repeat(64))),
    ] {
        fs::write(&path, bad).unwrap();
        jobs.deny();
    }
}

#[test]
fn unload_only_verified_jobs() {
    let jobs = Jobs::new();
    let mut expected = vec![jobs.lab.job(&jobs.node)];
    for name in ["runner.plist", "backup.plist", "restore.plist"] {
        expected.push(jobs.publish(&jobs.worker(name)));
    }
    jobs.live
        .borrow_mut()
        .insert("unrelated".into(), String::new());
    jobs.lab
        .cleanup_with(false, &|args| jobs.launch(args), || unreachable!());
    expected.sort();
    jobs.unloaded.borrow_mut().sort();
    assert_eq!(*jobs.unloaded.borrow(), expected);
    assert_eq!(jobs.live.borrow().len(), 1);
    assert!(jobs.live.borrow().contains_key("unrelated"));
}

#[test]
fn rescan_workers_after_timed_out_shutdown() {
    let jobs = Jobs::new();
    let node = jobs.lab.job(&jobs.node);
    let runner = jobs.publish(&jobs.worker("runner.plist"));
    jobs.lab.cleanup_with(true, &|args| jobs.launch(args), || {
        jobs.live.borrow_mut().remove(&node).unwrap();
        panic!("shutdown timed out");
    });
    assert_eq!(*jobs.unloaded.borrow(), [runner]);
    assert!(jobs.live.borrow().is_empty());
}

#[test]
fn rescan_workers_after_fallback_bootout() {
    let jobs = Jobs::new();
    let node = jobs.lab.job(&jobs.node);
    jobs.lab.cleanup_with(
        true,
        &|args| {
            if args == ["bootout", &node] {
                jobs.publish(&jobs.worker("runner.plist"));
            }
            jobs.launch(args)
        },
        || {},
    );
    assert_eq!(jobs.unloaded.borrow().len(), 2);
    assert!(jobs.live.borrow().is_empty());
}

#[test]
fn child_environment_contains_only_the_disposable_instance() {
    let jobs = Jobs::new();
    let lab = &jobs.lab;
    let program = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("env"))
        .find(|path| path.is_absolute() && path.is_file())
        .unwrap();
    let values = ok(run(&mut lab.command(program), None));
    let actual: BTreeMap<_, _> = values
        .lines()
        .map(|line| {
            let (name, value) = line.split_once('=').unwrap();
            (name.to_owned(), value.to_owned())
        })
        .collect();
    assert!(actual == lab.env, "unexpected child environment");
}
