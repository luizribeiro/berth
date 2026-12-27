use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use berth_privd_proto::{HostMode, PoolId, SocketFile};
use berth_types::{Generation, InstanceName, RuntimeId, Sha256, VmId, VolumeId};

use crate::{HostError, error::Context as _};

pub const MODE_VAR: &str = "BERTH_MODE";
pub const INSTANCE_VAR: &str = "BERTH_INSTANCE";
const CONFIG_VAR: &str = "BERTH_NODE_CONFIG";
const STATE_VAR: &str = "XDG_STATE_HOME";
const RUNTIME_VAR: &str = "XDG_RUNTIME_DIR";

/// The last byte of sun_path must fit the terminator.
const MAX_SOCKET_PATH: usize = if cfg!(target_os = "macos") { 103 } else { 107 };
/// The longest file name in a VM's runtime directory.
const LONGEST_SOCKET: &str = "serial.sock";

/// Environment variables as a parameter, so path rules can be tested.
pub trait Env {
    fn var(&self, name: &str) -> Option<OsString>;
}

// The supervisor pins a particular instance, config and bundle for each job.
// An inherited login environment must never redirect those jobs.
fn input_variable(env: &dyn Env, current: &'static str, legacy: &'static str) -> &'static str {
    if env.var(MODE_VAR).is_some() || (env.var(current).is_none() && env.var(legacy).is_some()) {
        legacy
    } else {
        current
    }
}

pub fn instance_variable() -> &'static str {
    input_variable(&ProcessEnv, "ROOST_INSTANCE", INSTANCE_VAR)
}

pub fn bundle_variable(env: &dyn Env) -> &'static str {
    input_variable(env, "ROOST_BUNDLE", "BERTH_BUNDLE")
}

pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

impl Env for BTreeMap<String, String> {
    fn var(&self, name: &str) -> Option<OsString> {
        self.get(name).map(Into::into)
    }
}

/// The only place that knows where anything lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    mode: HostMode,
    instance: Option<InstanceName>,
    config: PathBuf,
    explicit_config: Option<PathBuf>,
    state: PathBuf,
    runtime: PathBuf,
    units: PathBuf,
    gc_roots: PathBuf,
    environment: Vec<(String, String)>,
}

impl Paths {
    /// Without an instance, user mode uses `default` and system mode names nothing after it.
    pub fn new(
        mode: HostMode,
        instance: Option<&InstanceName>,
        env: &dyn Env,
    ) -> Result<Self, HostError> {
        let paths = match mode {
            HostMode::User => Self::user(instance, env)?,
            HostMode::System => Self::system(instance),
        };
        paths.checked()
    }

    /// For the programs that berth's units start: undoes [`Paths::environment`].
    pub fn from_env(env: &dyn Env) -> Result<Self, HostError> {
        let mode = match env.var(MODE_VAR).as_deref().and_then(|mode| mode.to_str()) {
            Some("user") => HostMode::User,
            Some("system") => HostMode::System,
            _ => {
                return Err(HostError::Invalid(format!(
                    "{MODE_VAR} must be `user` or `system`"
                )));
            }
        };
        let instance = env
            .var(INSTANCE_VAR)
            .map(|name| {
                name.to_str()
                    .and_then(|name| name.parse().ok())
                    .ok_or_else(|| HostError::Invalid(format!("{INSTANCE_VAR} is not a name")))
            })
            .transpose()?;
        Self::new(mode, instance.as_ref(), env)
    }

    fn user(instance: Option<&InstanceName>, env: &dyn Env) -> Result<Self, HostError> {
        let instance = match instance {
            Some(instance) => instance.clone(),
            None => "default"
                .parse()
                .map_err(|error| HostError::Invalid(format!("{error}")))?,
        };
        // The XDG specification says to ignore relative paths.
        let absolute = |name| {
            env.var(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let state_home = absolute(STATE_VAR)
            .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
            .ok_or_else(|| HostError::Invalid(format!("neither {STATE_VAR} nor HOME is set")))?;
        #[cfg(target_os = "macos")]
        let runtime_home =
            berth_darwin_runtime::runtime_home(env.var(RUNTIME_VAR).as_deref().map(Path::new))
                .context("resolving", RUNTIME_VAR)?;
        #[cfg(not(target_os = "macos"))]
        let runtime_home = absolute(RUNTIME_VAR)
            .ok_or_else(|| HostError::Invalid(format!("{RUNTIME_VAR} is not set")))?;
        let mut environment = vec![
            (MODE_VAR.to_owned(), "user".to_owned()),
            (INSTANCE_VAR.to_owned(), instance.to_string()),
        ];
        let config_var = input_variable(env, "ROOST_NODE_CONFIG", CONFIG_VAR);
        let explicit_config = env.var(config_var).map(PathBuf::from);
        if let Some(path) = &explicit_config
            && !crate::config::is_plain(path)
        {
            return Err(HostError::Invalid(format!(
                "{config_var} must be an absolute path without .."
            )));
        }
        for (name, path) in [(STATE_VAR, &state_home), (RUNTIME_VAR, &runtime_home)]
            .into_iter()
            .chain(explicit_config.iter().map(|p| (CONFIG_VAR, p)))
        {
            let text = path
                .to_str()
                .filter(|text| !text.contains(char::is_control))
                .ok_or_else(|| {
                    HostError::Invalid(format!(
                        "{} is not plain text",
                        if name == CONFIG_VAR { config_var } else { name }
                    ))
                })?;
            environment.push((name.to_owned(), text.to_owned()));
        }
        let state = state_home.join("berth").join(instance.as_str());
        Ok(Self {
            mode: HostMode::User,
            config: state.clone(),
            explicit_config,
            gc_roots: state.join("runtimes"),
            state,
            #[cfg(target_os = "macos")]
            runtime: berth_darwin_runtime::instance_runtime(&runtime_home, Some(&instance)),
            #[cfg(not(target_os = "macos"))]
            runtime: runtime_home.join("berth").join(instance.as_str()),
            units: runtime_home.join("systemd/user"),
            instance: Some(instance),
            environment,
        })
    }

    fn system(instance: Option<&InstanceName>) -> Self {
        let name = prefix(instance);
        let mut environment = vec![(MODE_VAR.to_owned(), "system".to_owned())];
        environment.extend(instance.map(|name| (INSTANCE_VAR.to_owned(), name.to_string())));
        Self {
            mode: HostMode::System,
            instance: instance.cloned(),
            config: Path::new("/etc").join(&name),
            explicit_config: None,
            state: Path::new("/var/lib").join(&name),
            runtime: Path::new("/run").join(&name),
            units: "/run/systemd/system".into(),
            gc_roots: Path::new("/nix/var/nix/gcroots").join(&name),
            environment,
        }
    }

    fn checked(self) -> Result<Self, HostError> {
        let any = VmId::new(berth_types::UnixMillis(0), [0; 10]);
        let longest = self.vm_private(&any).join(LONGEST_SOCKET);
        let length = longest.as_os_str().len();
        #[cfg(target_os = "macos")]
        let length = length.max(self.archive_socket(&any).as_os_str().len());
        if length > MAX_SOCKET_PATH {
            return Err(HostError::Invalid(format!(
                "{} is too long a directory for sockets",
                self.runtime.display()
            )));
        }
        Ok(self)
    }

    /// The same layout under another root directory, for tests of system mode.
    #[must_use]
    pub fn under(mut self, root: &Path) -> Self {
        for path in [
            &mut self.config,
            &mut self.state,
            &mut self.runtime,
            &mut self.units,
            &mut self.gc_roots,
        ] {
            *path = root.join(path.strip_prefix("/").unwrap_or(path));
        }
        self
    }

    pub fn mode(&self) -> HostMode {
        self.mode
    }

    pub fn instance(&self) -> Option<&InstanceName> {
        self.instance.as_ref()
    }

    /// What every unit is called after.
    pub fn unit_prefix(&self) -> String {
        prefix(self.instance.as_ref())
    }

    /// What a program needs in its environment to find the same paths.
    pub fn environment(&self) -> &[(String, String)] {
        &self.environment
    }

    pub fn node_config(&self) -> PathBuf {
        self.explicit_config
            .clone()
            .unwrap_or_else(|| self.config.join("node.toml"))
    }

    pub fn requires_node_config(&self) -> bool {
        self.explicit_config.is_some()
    }

    pub(crate) fn check_user_directories(&self) -> Result<(), HostError> {
        // A runtime cleanup must never reach persistent data. Either the XDG home
        // or a component below it can be an alias on a case-insensitive filesystem.
        fn resolve(instance: &Path) -> Result<[PathBuf; 2], HostError> {
            let home = instance
                .ancestors()
                .nth(2)
                .ok_or_else(|| HostError::Invalid("missing XDG home".into()))?;
            let real = |path: &Path| path.canonicalize().context("finding", path.display());
            Ok([real(home)?, real(instance)?])
        }
        fn id(path: &Path) -> Result<(u64, u64), HostError> {
            let info = path.metadata().context("reading", path.display())?;
            Ok((info.dev(), info.ino()))
        }
        let state = resolve(self.state())?;
        let runtime = resolve(self.runtime())?;
        for (tree, other) in [(&state, &runtime), (&runtime, &state)] {
            let roots = [id(&other[0])?, id(&other[1])?];
            for path in tree.iter().flat_map(|path| path.ancestors()) {
                if roots.contains(&id(path)?) {
                    return Err(HostError::Invalid(format!(
                        "use separate, non-overlapping {STATE_VAR} and {RUNTIME_VAR} directories"
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn runtime(&self) -> &Path {
        &self.runtime
    }

    /// Where the drop-ins of single VMs go, and in user mode every unit. Empty after a reboot.
    pub fn units(&self) -> &Path {
        &self.units
    }

    pub fn daemon(&self) -> PathBuf {
        self.state.join("daemon")
    }

    /// An empty directory that has the owner of [`Self::daemon`]. The units of a VM see it in that
    /// place, so they learn berthd's account and nothing else.
    pub(crate) fn daemon_account(&self) -> PathBuf {
        self.state.join("account")
    }

    pub fn database(&self) -> PathBuf {
        self.daemon().join("berth.db")
    }

    pub fn node_key(&self) -> PathBuf {
        self.daemon().join("node.key")
    }

    pub fn transport_key(&self) -> PathBuf {
        self.daemon().join("transport.key")
    }

    /// Written by berthd and read by the relay, except for the log of whom the relay refused.
    pub fn relay(&self) -> PathBuf {
        self.state.join("relay")
    }

    pub fn api_socket(&self) -> PathBuf {
        self.runtime.join("api.sock")
    }

    pub fn privd_core_socket(&self) -> PathBuf {
        self.runtime.join("privd-core.sock")
    }

    pub fn privd_storage_socket(&self) -> PathBuf {
        self.runtime.join("privd-storage.sock")
    }

    pub fn runtimes(&self) -> PathBuf {
        self.state.join("runtimes")
    }

    pub fn runtime_file(&self, runtime: &RuntimeId) -> PathBuf {
        self.runtimes().join(format!("{runtime}.toml"))
    }

    /// A link that keeps Nix from deleting the programs of a runtime.
    pub fn gc_root(&self, runtime: &RuntimeId) -> PathBuf {
        self.gc_roots.join(runtime.to_string())
    }

    /// Links of the same kind for the programs that the units of a user run.
    pub fn program_roots(&self) -> PathBuf {
        self.state.join("programs")
    }

    pub(crate) fn gc_roots(&self) -> &Path {
        &self.gc_roots
    }

    /// Has a directory for each VM.
    pub fn vms(&self) -> PathBuf {
        self.state.join("vm")
    }

    /// The highest account that a VM ever had.
    pub(crate) fn last_uid(&self) -> PathBuf {
        self.vms().join("last-uid")
    }

    pub(crate) fn users_and_groups(&self) -> [PathBuf; 2] {
        ["passwd", "group"].map(|name| self.config.with_file_name(name))
    }

    /// How long the VMs may hold up the host when it goes down.
    pub(crate) fn shutdown_limit(&self) -> PathBuf {
        self.vms().join("shutdown-limit")
    }

    /// The most memory that all VMs together may use, as systemd reads it.
    pub(crate) fn memory_limit(&self) -> PathBuf {
        self.vms().join("memory-limit.conf")
    }

    /// Where the host says which accounts its users may use in namespaces of their own.
    pub(crate) fn subordinate_ids(&self) -> [PathBuf; 2] {
        ["subuid", "subgid"].map(|name| self.config.with_file_name(name))
    }

    pub fn vm_state(&self, vm: &VmId) -> PathBuf {
        self.vms().join(vm.to_string())
    }

    /// The account that the VM's processes run as.
    pub fn uid_file(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("uid")
    }

    pub(crate) fn vm_lock(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("lock")
    }

    // The launcher's mount namespace sees only this VM's directory under vm/.
    pub(crate) fn move_block(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("move")
    }

    /// Exists while the user wants the VM stopped, also across a reboot of the host.
    pub fn stopped_file(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("stopped")
    }

    pub fn autostart_file(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("autostart")
    }

    pub fn generations(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("gen")
    }

    pub fn generation(&self, vm: &VmId, generation: Generation) -> PathBuf {
        self.generations(vm).join(generation.to_string())
    }

    /// A link to the generation that the units use.
    pub fn current(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("current")
    }

    pub fn launch_file(&self, vm: &VmId, generation: Generation) -> PathBuf {
        self.generation(vm, generation).join("launch.bin")
    }

    /// Which disks the program for backups gets.
    pub fn archive_file(&self, vm: &VmId) -> PathBuf {
        self.vm_state(vm).join("archive.bin")
    }

    pub fn pools(&self) -> PathBuf {
        self.state.join("pools")
    }

    /// A directory, or a link to the directory that the administrator chose.
    pub fn pool(&self, pool: &PoolId) -> PathBuf {
        self.pools().join(pool.0.as_str())
    }

    /// Which disk the pool is on. Lies next to the pool, because without the disk nothing in it can be
    /// read.
    pub(crate) fn pool_id(&self, pool: &PoolId) -> PathBuf {
        self.pools().join(format!(".{}.id", pool.0))
    }

    pub fn volumes(&self, pool: &PoolId) -> PathBuf {
        self.pool(pool).join("volumes")
    }

    pub fn volume(&self, pool: &PoolId, volume: &VolumeId) -> PathBuf {
        self.volumes(pool).join(volume.to_string())
    }

    pub fn images(&self, pool: &PoolId) -> PathBuf {
        self.pool(pool).join("images")
    }

    pub fn image(&self, pool: &PoolId, digest: &Sha256) -> PathBuf {
        self.images(pool).join(digest.to_string())
    }

    /// Where berthd puts an image before it asks for its admission.
    pub fn staging(&self, pool: &PoolId) -> PathBuf {
        self.pool(pool).join("staging")
    }

    pub(crate) fn vm_runtimes(&self) -> PathBuf {
        self.runtime.join("vm")
    }

    pub fn vm_runtime(&self, vm: &VmId) -> PathBuf {
        self.vm_runtimes().join(vm.to_string())
    }

    /// What the launcher and systemd say about the current run. The VM's account cannot write here.
    pub fn vm_record(&self, vm: &VmId) -> PathBuf {
        self.vm_runtime(vm).join("rec")
    }

    /// Only the VM's own account may enter.
    pub fn vm_private(&self, vm: &VmId) -> PathBuf {
        self.vm_runtime(vm).join("rt")
    }

    pub fn vm_socket(&self, vm: &VmId, socket: SocketFile) -> PathBuf {
        self.vm_private(vm).join(socket.file_name())
    }

    /// berthd may enter this one.
    pub fn vm_shared(&self, vm: &VmId) -> PathBuf {
        self.vm_runtime(vm).join("io")
    }

    pub fn control_socket(&self, vm: &VmId) -> PathBuf {
        self.vm_shared(vm).join("ctl.sock")
    }

    /// Of the program that reads or writes the disks for a backup.
    pub fn archive_socket(&self, vm: &VmId) -> PathBuf {
        self.vm_shared(vm).join("archive.sock")
    }
}

fn prefix(instance: Option<&InstanceName>) -> String {
    match instance {
        Some(instance) => format!("berth-{instance}"),
        None => "berth".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use berth_types::UnixMillis;

    use super::*;

    fn env(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
        vars.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn login() -> BTreeMap<String, String> {
        env(&[("HOME", "/home/me"), ("XDG_RUNTIME_DIR", "/run/user/1000")])
    }

    #[test]
    fn current_login_settings_take_priority_but_cannot_redirect_a_job() {
        let mut vars = login();
        vars.insert(CONFIG_VAR.into(), "/old.toml".into());
        vars.insert("ROOST_NODE_CONFIG".into(), "/current.toml".into());
        vars.insert("BERTH_BUNDLE".into(), "/old".into());
        vars.insert("ROOST_BUNDLE".into(), "/current".into());
        let paths = Paths::new(HostMode::User, None, &vars).unwrap();
        assert_eq!(paths.node_config(), Path::new("/current.toml"));
        assert_eq!(bundle_variable(&vars), "ROOST_BUNDLE");
        let mut job: BTreeMap<_, _> = paths.environment().iter().cloned().collect();
        job.insert("ROOST_NODE_CONFIG".into(), "/inherited.toml".into());
        job.insert("BERTH_BUNDLE".into(), "/pinned".into());
        job.insert("ROOST_BUNDLE".into(), "/inherited".into());
        assert_eq!(Paths::from_env(&job).unwrap(), paths);
        assert_eq!(job[bundle_variable(&job)], "/pinned");
    }

    #[test]
    fn explicit_user_configuration_follows_helpers_and_cannot_affect_system_mode() {
        let mut vars = login();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("mounted.toml");
        vars.insert(CONFIG_VAR.into(), file.display().to_string());
        let paths = Paths::new(HostMode::User, None, &vars).unwrap();
        let helpers = Paths::from_env(
            &paths
                .environment()
                .iter()
                .cloned()
                .collect::<BTreeMap<_, _>>(),
        )
        .unwrap();
        assert_eq!(helpers.node_config(), file);
        assert!(crate::storage_roots(&helpers).is_err());
        std::fs::write(&file, r#"storageRoots = ["/srv/disks"]"#).unwrap();
        assert_eq!(
            crate::storage_roots(&helpers).unwrap(),
            [Path::new("/srv/disks")]
        );
        let system = Paths::new(HostMode::System, None, &vars).unwrap();
        assert!(!system.requires_node_config());
        assert_eq!(system.node_config(), Path::new("/etc/berth/node.toml"));
        for invalid in ["", "node.toml", "/srv/../node.toml", "/srv/\n"] {
            vars.insert(CONFIG_VAR.into(), invalid.into());
            assert!(Paths::new(HostMode::User, None, &vars).is_err());
        }
    }

    fn user_paths(root: &Path, state: &str, runtime: &str, managed: bool) -> Paths {
        let mut vars = env(&[(STATE_VAR, state), (RUNTIME_VAR, runtime)]);
        if managed {
            vars.insert(CONFIG_VAR.into(), "/node.toml".into());
        }
        Paths::new(HostMode::User, None, &vars).unwrap().under(root)
    }

    #[test]
    fn managed_state_and_runtime_cannot_overlap_even_through_aliases() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = root.join("state/berth/default");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o750)).unwrap();
        symlink("state", root.join("alias")).unwrap();
        std::fs::create_dir(root.join("runtime")).unwrap();
        symlink("../state/berth", root.join("runtime/berth")).unwrap();
        for (a, b) in [
            ("/state", "/state"),
            ("/state", "/alias"),
            ("/state", "/alias/run"),
            ("/alias/run", "/state"),
            ("/state", "/runtime"),
        ] {
            let paths = user_paths(root, a, b, true);
            let error = crate::prepare_user(&paths).unwrap_err();
            assert!(error.to_string().contains("non-overlapping"), "{error}");
            assert_eq!(state.metadata().unwrap().mode() & 0o777, 0o750);
            assert!(!paths.daemon().exists());
        }
        let separate = user_paths(root, "/state", "/run", true);
        crate::prepare_user(&separate).unwrap();
        assert!(separate.daemon().is_dir());
    }

    #[test]
    fn an_unmanaged_user_can_keep_a_shared_xdg_home() {
        let temp = tempfile::tempdir().unwrap();
        let paths = user_paths(temp.path(), "/home", "/home", false);
        crate::prepare_user(&paths).unwrap();
        assert!(paths.daemon().is_dir());
    }

    #[test]
    fn user_mode_lives_in_the_xdg_directories() {
        let vm = VmId::new(UnixMillis(1), [0; 10]);
        let paths = Paths::new(HostMode::User, None, &login()).unwrap();
        assert_eq!(paths.state(), "/home/me/.local/state/berth/default");
        assert_eq!(
            paths.control_socket(&vm),
            Path::new("/run/user/1000/berth/default/vm")
                .join(vm.to_string())
                .join("io/ctl.sock")
        );
        assert_eq!(paths.unit_prefix(), "berth-default");
        assert_eq!(
            paths.node_config(),
            Path::new("/home/me/.local/state/berth/default/node.toml")
        );

        let mut moved = login();
        moved.insert("XDG_STATE_HOME".into(), "/data".into());
        let name = "test".parse().unwrap();
        let paths = Paths::new(HostMode::User, Some(&name), &moved).unwrap();
        assert_eq!(paths.state(), "/data/berth/test");
    }

    #[test]
    fn system_mode_ignores_the_environment() {
        let paths = Paths::new(HostMode::System, None, &login()).unwrap();
        assert_eq!(paths.state(), "/var/lib/berth");
        assert_eq!(paths.api_socket(), Path::new("/run/berth/api.sock"));
        assert_eq!(paths.node_config(), Path::new("/etc/berth/node.toml"));
        assert_eq!(paths.unit_prefix(), "berth");
        let runtime = RuntimeId(berth_types::Blake3::of(b""));
        assert_eq!(
            paths.gc_root(&runtime).parent(),
            Some(Path::new("/nix/var/nix/gcroots/berth"))
        );
    }

    #[test]
    fn relative_and_missing_directories_are_refused() {
        for vars in [
            #[cfg(not(target_os = "macos"))]
            &[("HOME", "/home/me")][..],
            &[("XDG_RUNTIME_DIR", "/run/user/1000"), ("HOME", "me")],
            &[("XDG_RUNTIME_DIR", "run"), ("HOME", "/home/me")],
        ] {
            Paths::new(HostMode::User, None, &env(vars)).unwrap_err();
        }
    }

    #[test]
    fn sockets_fit_even_with_the_longest_instance_name() {
        let longest = "a".repeat(24).parse().unwrap();
        Paths::new(HostMode::User, Some(&longest), &login()).unwrap();
        let mut deep = login();
        deep.insert("XDG_RUNTIME_DIR".into(), format!("/tmp/{}", "x".repeat(40)));
        Paths::new(HostMode::User, None, &deep).unwrap_err();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_default_runtime_fits_the_longest_instance_and_uses_the_client_socket() {
        let environment = env(&[("HOME", "/Users/me")]);
        let name = "a".repeat(24).parse().unwrap();
        let paths = Paths::new(HostMode::User, Some(&name), &environment).unwrap();
        let guest = VmId::new(UnixMillis(0), [0; 10]);
        assert!(paths.archive_socket(&guest).as_os_str().len() <= MAX_SOCKET_PATH);
        assert_eq!(
            paths.api_socket(),
            berth_darwin_runtime::api_socket(None, Some(&name)).unwrap()
        );
        let unit: BTreeMap<String, String> = paths.environment().iter().cloned().collect();
        assert_eq!(Paths::from_env(&unit).unwrap(), paths);

        let longest_uid = env(&[
            ("HOME", "/Users/me"),
            ("XDG_RUNTIME_DIR", "/tmp/bt.ffffffff"),
        ]);
        let paths = Paths::new(HostMode::User, Some(&name), &longest_uid).unwrap();
        assert_eq!(
            paths.archive_socket(&guest).as_os_str().len(),
            MAX_SOCKET_PATH
        );
    }

    #[test]
    fn a_unit_finds_the_paths_of_the_daemon_that_wrote_it() {
        let name = "test".parse().unwrap();
        for (mode, instance) in [
            (HostMode::User, Some(&name)),
            (HostMode::System, None),
            (HostMode::System, Some(&name)),
        ] {
            let paths = Paths::new(mode, instance, &login()).unwrap();
            let unit: BTreeMap<String, String> = paths.environment().iter().cloned().collect();
            assert_eq!(Paths::from_env(&unit).unwrap(), paths);
        }
        Paths::from_env(&login()).unwrap_err();
    }
}
