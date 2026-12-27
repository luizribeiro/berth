use super::*;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    panic::{AssertUnwindSafe, catch_unwind},
};
use tempfile::TempDir;

#[path = "lab/tests.rs"]
mod tests;

const KEYS: [&str; 3] = ["BERTH_INSTANCE", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"];

pub(super) struct Lab {
    pub(super) home: PathBuf,
    pub(super) state: PathBuf,
    pub(super) env: BTreeMap<String, String>,
    scratch: Option<TempDir>,
}

impl Lab {
    pub(super) fn new(name: &str) -> Self {
        Self::with_bundle(name, berth_e2e::bundle().canonicalize().unwrap())
    }

    pub(super) fn with_bundle(name: &str, bundle: PathBuf) -> Self {
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
        let scratch = tempfile::Builder::new()
            .prefix("br.")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let home = scratch.path().to_owned();
        let state = home.join("s/berth").join(name);
        let mut env = BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            ("BERTH_INSTANCE".into(), name.into()),
        ]);
        for (key, path) in [
            ("HOME", home.clone()),
            ("XDG_CONFIG_HOME", home.join("config")),
            ("XDG_STATE_HOME", home.join("s")),
            ("XDG_RUNTIME_DIR", home.join("r")),
            ("BERTH_BUNDLE", bundle),
        ] {
            env.insert(key.into(), path.to_str().unwrap().into());
        }
        Self {
            home,
            state,
            env,
            scratch: Some(scratch),
        }
    }

    pub(super) fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear().envs(&self.env);
        cmd
    }

    fn check_path(&self, path: &Path) {
        assert_eq!(self.home, self.scratch.as_ref().unwrap().path());
        assert_eq!(self.home, Path::new(&self.env["HOME"]));
        assert_eq!(self.home.join("s"), Path::new(&self.env["XDG_STATE_HOME"]));
        assert_eq!(
            self.state,
            self.home.join("s/berth").join(&self.env["BERTH_INSTANCE"])
        );
        let home = self.home.canonicalize().unwrap();
        assert_eq!(
            home.parent().unwrap(),
            Path::new("/tmp").canonicalize().unwrap()
        );
        let info = self.home.symlink_metadata().unwrap();
        assert!(info.is_dir());
        assert_eq!(info.uid(), rustix::process::getuid().as_raw());
        assert_eq!(info.mode() & 0o077, 0);
        let relative = path.strip_prefix(&self.home).unwrap();
        assert_eq!(path.canonicalize().unwrap(), home.join(relative));
    }

    fn label(&self, path: &Path) -> String {
        let state = self.state.canonicalize().unwrap();
        let id = berth_types::Blake3::of(state.as_os_str().as_encoded_bytes());
        let prefix = format!("org.berth.vz.{id}");
        if path == self.state.join("node.plist") {
            return prefix;
        }
        let dir = path.parent().unwrap();
        assert_eq!(dir.parent().unwrap(), self.state.join("vm"));
        let uid = dir.file_name().unwrap().to_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(uid).unwrap().to_string(), uid);
        match path.file_name().unwrap().to_str().unwrap() {
            "runner.plist" => format!("{prefix}.{uid}"),
            "restore.plist" => format!("{prefix}.restore.{uid}"),
            "backup.plist" => format!("{prefix}.backup.{uid}"),
            _ => panic!("unexpected job {path:?}"),
        }
    }

    pub(super) fn job(&self, path: &Path) -> String {
        self.check_path(path);
        let label = self.label(path);
        let file = owned_file(path, false);
        let info = file.metadata().unwrap();
        assert_eq!(info.mode() & 0o077, 0, "{path:?}");
        let mut bytes = Vec::new();
        file.take(65537).read_to_end(&mut bytes).unwrap();
        assert!(bytes.len() <= 65536 && bytes.len() as u64 == info.len());
        let plist: Value = plist::from_bytes(&bytes).unwrap();
        assert_eq!(plist["Label"], label, "{path:?}");
        let settings = &plist["EnvironmentVariables"];
        assert_eq!(settings["BERTH_MODE"], "user");
        for key in KEYS {
            assert_eq!(settings[key], self.env[key], "{path:?} {key}");
        }
        let node = self.state.join("node.plist");
        if path != node && node.try_exists().unwrap() {
            self.job(&node);
        }
        let uid = rustix::process::getuid().as_raw();
        format!("user/{uid}/{label}")
    }

    fn launchctl(&self, args: &[&str]) -> Output {
        run(self.command("/bin/launchctl").args(args), None)
    }

    fn inspect(&self, path: &Path, launch: &impl Fn(&[&str]) -> Output) -> Option<String> {
        let target = self.job(path);
        let info = launch(&["print", &target]);
        if info.status.code() == Some(113) {
            return None;
        }
        let text = ok(info);
        assert!(text.starts_with(&format!("{target} = {{\n")));
        let unique = |prefix: &str, value: &str| {
            let values = text.lines().filter_map(|line| line.strip_prefix(prefix));
            assert!(
                values.eq([value]),
                "ambiguous or foreign {prefix} for {target}"
            );
        };
        unique("\tpath = ", path.canonicalize().unwrap().to_str().unwrap());
        for key in KEYS {
            unique(&format!("\t\t{key} => "), &self.env[key]);
        }
        Some(target)
    }

    pub(super) fn loaded(&self, path: &Path) -> Option<String> {
        self.inspect(path, &|args| self.launchctl(args))
    }

    pub(super) fn kill_node(&self) {
        let target = self
            .loaded(&self.state.join("node.plist"))
            .expect("test daemon is not loaded");
        ok(self.launchctl(&["kill", "SIGKILL", &target]));
    }

    pub(super) fn wait_unloaded(&self, target: &str) {
        wait_unloaded(target, &|args| self.launchctl(args));
    }

    fn jobs(&self, launch: &impl Fn(&[&str]) -> Output) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let node = self.state.join("node.plist");
        if node.try_exists().unwrap() {
            paths.push(node);
        }
        let vms = self.state.join("vm");
        if vms.try_exists().unwrap() {
            self.check_path(&vms);
            for entry in fs::read_dir(vms).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                assert!(!kind.is_symlink());
                if kind.is_dir() {
                    for file in fs::read_dir(entry.path()).unwrap() {
                        let path = file.unwrap().path();
                        if path.extension() == Some(OsStr::new("plist")) {
                            paths.push(path);
                        }
                    }
                }
            }
        }
        paths.retain(|path| self.inspect(path, launch).is_some());
        paths
    }

    fn cleanup_with(&self, daemon: bool, launch: &impl Fn(&[&str]) -> Output, down: impl FnOnce()) {
        let mut paths = self.jobs(launch);
        let unload = |path: &Path| {
            if let Some(target) = self.inspect(path, launch) {
                launch(&["bootout", &target]);
                wait_unloaded(&target, launch);
            }
        };
        let node = self.state.join("node.plist");
        if paths.contains(&node) {
            if daemon {
                let _ = catch_unwind(AssertUnwindSafe(down));
            }
            if node.try_exists().unwrap() {
                unload(&node);
            }
            // A timed-out start can publish another runner until the node is unloaded.
            paths = self.jobs(launch);
            assert!(!paths.contains(&node));
        }
        for path in paths {
            unload(&path);
        }
    }

    pub(super) fn cleanup(&self, daemon: bool) {
        self.cleanup_with(daemon, &|args| self.launchctl(args), || {
            run(
                self.command(bin("berthd"))
                    .args(["user", "down", "--stop-vms"]),
                None,
            );
        });
    }
}

fn wait_unloaded(target: &str, launch: &impl Fn(&[&str]) -> Output) {
    wait_for(|| (launch(&["print", target]).status.code() == Some(113)).then_some(()));
}

impl Drop for Lab {
    fn drop(&mut self) {
        if self.scratch.is_none() {
            return;
        }
        if let Err(error) = catch_unwind(|| self.cleanup(true)) {
            let saved = self.scratch.take().unwrap().keep();
            eprintln!("could not verify cleanup, retained {saved:?}");
            if !std::thread::panicking() {
                std::panic::resume_unwind(error);
            }
        }
    }
}
