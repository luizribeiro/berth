use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use berth_api::{NoBody, NoPath, NoQuery, ops::VERSION_GET};
use berth_client::Client;
use berth_types::{InstanceName, VmId};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;
use tokio::time::{Instant, sleep};

use crate::{ClientEnv, bin, client_env::berth};

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Default)]
pub struct InstanceOptions {
    /// Run no guests.
    pub fake: bool,
    /// Accept other nodes and clients on a free port of 127.0.0.1.
    pub listen: bool,
    /// Also run a relay on 127.0.0.1.
    pub relay: bool,
    pub node_name: Option<String>,
}

/// One berthd with its own state, runtime directory, units and ports. Dropping it removes all of
/// them, also when the test panics.
pub struct Instance {
    name: InstanceName,
    root: TempDir,
    state: PathBuf,
    runtime: PathBuf,
    options: InstanceOptions,
    failpoints: String,
    daemon: Option<Child>,
}

/// A directory of this user alone, named as `scripts/e2e-gc` expects it.
fn new_root() -> anyhow::Result<(InstanceName, TempDir)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("berth-test-{:x}{next:02x}", std::process::id());
        // Socket paths are limited, so the directory cannot be wherever TMPDIR points.
        let root = tempfile::Builder::new()
            .prefix(&name)
            .rand_bytes(0)
            .tempdir_in("/tmp");
        match root {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            root => return Ok((name.parse()?, root?)),
        }
    }
}

impl Instance {
    /// Returns once the API answers.
    pub async fn start(options: InstanceOptions) -> anyhow::Result<Self> {
        ensure!(
            options.fake,
            "instances that run guests are not implemented yet"
        );
        ensure!(
            !options.listen && !options.relay,
            "instances that listen on the network are not implemented yet"
        );
        let (name, root) = new_root()?;
        let mut private = DirBuilder::new();
        private.recursive(true).mode(0o700);
        let state = root.path().join("state/berth").join(name.as_str());
        private.create(&state)?;
        let owner = root.path().join("state/owner.pid");
        fs::write(owner, std::process::id().to_string())?;
        if let Some(node) = &options.node_name {
            fs::write(state.join("node.toml"), format!("name = {node:?}\n"))?;
        }
        let mut instance = Self {
            runtime: root.path().join("berth").join(name.as_str()),
            name,
            root,
            state,
            options,
            failpoints: String::new(),
            daemon: None,
        };
        instance.start_daemon().await?;
        Ok(instance)
    }

    /// Unique, and always begins with `berth-test-`.
    pub fn name(&self) -> &InstanceName {
        &self.name
    }

    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    pub fn api_socket(&self) -> PathBuf {
        self.runtime.join("api.sock")
    }

    pub async fn client(&self) -> anyhow::Result<Client> {
        Ok(Client::local(&self.api_socket()).await?)
    }

    /// Fake units need no systemd, so they stay out of the user's own runtime directory. Socket
    /// paths leave no room for another directory in here.
    fn runtime_home(&self) -> &Path {
        self.root.path()
    }

    /// Runs the CLI against this instance.
    pub async fn berth(&self, args: &[&str]) -> anyhow::Result<Output> {
        let runtime = self.runtime_home();
        let env = [
            ("BERTH_INSTANCE", OsStr::new(self.name.as_str())),
            ("XDG_RUNTIME_DIR", runtime.as_os_str()),
        ];
        Ok(berth(self.root.path(), &env, args).await?)
    }

    fn daemon(&mut self) -> anyhow::Result<&mut Child> {
        self.daemon.as_mut().context("berthd is not running")
    }

    pub fn daemon_pid(&self) -> anyhow::Result<u32> {
        let daemon = self.daemon.as_ref().context("berthd is not running")?;
        Ok(daemon.id())
    }

    /// SIGKILL, as in a crash. VMs must not notice.
    pub async fn kill_daemon(&mut self) -> anyhow::Result<()> {
        self.daemon()?.kill()?;
        self.wait_for_exit().await?;
        Ok(())
    }

    /// Asks berthd to stop, as systemd does.
    pub async fn stop_daemon(&mut self) -> anyhow::Result<()> {
        let pid = Pid::from_child(self.daemon()?);
        kill_process(pid, Signal::TERM)?;
        let status = self.wait_for_exit().await?;
        ensure!(
            status.success(),
            "berthd ended with {status}\n{}",
            self.log()
        );
        Ok(())
    }

    async fn wait_for_exit(&mut self) -> anyhow::Result<std::process::ExitStatus> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.daemon()?.try_wait()? {
                self.daemon = None;
                return Ok(status);
            }
            ensure!(
                Instant::now() < deadline,
                "berthd does not end\n{}",
                self.log()
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// For every daemon that starts from now on: `<name>=abort|pause[,…]`.
    pub fn set_failpoints(&mut self, spec: &str) {
        spec.clone_into(&mut self.failpoints);
    }

    pub async fn start_daemon(&mut self) -> anyhow::Result<()> {
        ensure!(self.daemon.is_none(), "berthd is running already");
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.log_file())?;
        let backend = if self.options.fake { "fake" } else { "qemu" };
        let daemon = Command::new(bin("berthd"))
            .args(["--instance", self.name.as_str(), "--backend", backend])
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_RUNTIME_DIR", self.runtime_home())
            .envs(nix_directory().map(|directory| ("PATH", directory)))
            .env("BERTH_FAILPOINTS", &self.failpoints)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("starting berthd")?;
        self.daemon = Some(daemon);
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.daemon()?.try_wait()? {
                self.daemon = None;
                bail!("berthd ended with {status}\n{}", self.log());
            }
            if let Ok(client) = self.client().await
                && let Ok(_) = (client.call(&VERSION_GET, NoPath {}, NoQuery {}, NoBody)).await
            {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "berthd does not answer\n{}",
                self.log()
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn log_file(&self) -> PathBuf {
        self.root.path().join("berthd.log")
    }

    /// What berthd wrote so far.
    pub fn log(&self) -> String {
        fs::read_to_string(self.log_file()).unwrap_or_default()
    }

    /// The guest kernel's boot id. It changes if the guest restarted.
    pub async fn boot_id(&self, _vm: &VmId) -> anyhow::Result<String> {
        bail!("instances that run guests are not implemented yet")
    }

    pub async fn wait_console(&self, _vm: &VmId, _text: &str) -> anyhow::Result<()> {
        bail!("instances that run guests are not implemented yet")
    }

    /// A user on another machine, invited with this role.
    pub async fn invite_client(&self, _user: &str, _role: &str) -> anyhow::Result<ClientEnv> {
        bail!("instances that others can reach are not implemented yet")
    }

    /// Units, processes, sockets and directories that still exist. Empty after a clean shutdown.
    pub fn leftovers(&self) -> anyhow::Result<Vec<String>> {
        let mut found = Vec::new();
        found.extend(
            self.daemon
                .as_ref()
                .map(|daemon| format!("process {}", daemon.id())),
        );
        let socket = self.api_socket();
        if socket.try_exists()? {
            found.push(socket.display().to_string());
        }
        for directory in [
            self.runtime_home().join("systemd/user"),
            self.runtime.join("vm"),
            self.state.join("vm"),
            self.state.join("pools/default/volumes"),
        ] {
            let entries = match fs::read_dir(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                entries => entries?,
            };
            for entry in entries {
                found.push(entry?.path().display().to_string());
            }
        }
        Ok(found)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        if std::thread::panicking() {
            eprintln!("{} said:\n{}", self.name, self.log());
        }
    }
}

/// All that berthd may find by name: it protects the guests' programs from garbage collection.
fn nix_directory() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .find(|directory| directory.join("nix-store").is_file())
}
