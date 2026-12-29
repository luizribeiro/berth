use std::{
    ffi::OsString,
    fs::{self, DirBuilder, File},
    io,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::unix::{fs::DirBuilderExt, net::UnixDatagram},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use roost_auth::SoftwareKey;
use roost_client::Client;
use roost_types::InstanceName;
use rustix::{
    io::Errno,
    process::{Pid, Resource, Rlimit, Signal, getrlimit, kill_process, setrlimit},
};
use tempfile::TempDir;
use tokio::{
    sync::OnceCell,
    time::{Instant, sleep},
};

use crate::{bin, bundle, client_env::roost};

/// Many times what it takes on a machine that has nothing else to do.
pub(crate) const PATIENCE: Duration = Duration::from_secs(60);

const LISTEN_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Target {
    #[default]
    Qemu,
    Fake,
    /// Changing the backend of a VM needs an ARM guest even when CI only has x86 runners.
    FakeArm64,
}

impl Target {
    pub fn is_fake(self) -> bool {
        matches!(self, Self::Fake | Self::FakeArm64)
    }

    pub async fn node(self, name: &str) -> anyhow::Result<Instance> {
        Instance::start(InstanceOptions {
            target: self,
            listen: true,
            node_name: Some(name.to_owned()),
            ..InstanceOptions::default()
        })
        .await
    }
}

#[derive(Clone, Debug, Default)]
pub struct InstanceOptions {
    pub target: Target,
    /// Accept other nodes and clients on a free port of 127.0.0.1.
    pub listen: bool,
    /// Also run a relay on 127.0.0.1.
    pub relay: bool,
    pub node_name: Option<String>,
}

/// One roostd with its own state, runtime directory, units and ports. Dropping it removes all of
/// them, also when the test panics.
pub struct Instance {
    name: InstanceName,
    root: TempDir,
    state: PathBuf,
    /// Where systemd looks for the user's units.
    runtime_home: PathBuf,
    runtime: PathBuf,
    options: InstanceOptions,
    failpoints: String,
    /// The key that owns this node's fleet, once the test has taken it over.
    pub(crate) authority: OnceCell<SoftwareKey>,
    daemon: Option<Child>,
    /// Only without real units, because then nobody else starts one.
    relay: Option<Child>,
}

/// A directory of this user alone, named as `scripts/e2e-gc` expects it.
fn new_root() -> anyhow::Result<(InstanceName, TempDir)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("roost-test-{:x}{next:02x}", std::process::id());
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

/// A port of 127.0.0.1 that nobody uses. Others learn the address from the fleet, so it has to be
/// known before the daemon starts.
fn free_udp_port() -> io::Result<u16> {
    Ok(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

fn free_tcp_port() -> io::Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

impl Instance {
    /// Returns once the API answers, and the relay if there is one.
    pub async fn start(options: InstanceOptions) -> anyhow::Result<Self> {
        Self::start_with(options, "").await
    }

    /// `config` is added to the node's `node.toml`.
    pub async fn start_with(options: InstanceOptions, config: &str) -> anyhow::Result<Self> {
        Self::start_with_port(options, config, free_udp_port).await
    }

    /// A test can propose an occupied port to force a collision on the first attempt.
    pub async fn start_with_port(
        options: InstanceOptions,
        config: &str,
        mut free_port: impl FnMut() -> io::Result<u16>,
    ) -> anyhow::Result<Self> {
        if !options.listen {
            return Self::start_once(options, config, None).await;
        }
        // The initial signed roster uses this port. If another socket takes it before roostd can
        // listen, the next attempt needs a fresh state directory.
        for _ in 1..LISTEN_ATTEMPTS {
            let attempt = Self::start_once(options.clone(), config, Some(free_port()?)).await;
            match attempt {
                Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::ADDRINUSE) => {}
                result => return result,
            }
        }
        Self::start_once(options, config, Some(free_port()?)).await
    }

    async fn start_once(
        options: InstanceOptions,
        config: &str,
        port: Option<u16>,
    ) -> anyhow::Result<Self> {
        let (name, root) = new_root()?;
        let mut private = DirBuilder::new();
        private.recursive(true).mode(0o700);
        let state = root.path().join("state/roost").join(name.as_str());
        private.create(&state)?;
        let owner = root.path().join("state/owner.pid");
        fs::write(owner, std::process::id().to_string())?;
        let mut text = String::new();
        if let Some(node) = &options.node_name {
            text += &format!("name = {node:?}\n");
        }
        if let Some(port) = port {
            text += &format!("listen.iroh = \"127.0.0.1:{port}\"\n");
        }
        fs::write(state.join("node.toml"), text + config)?;
        // Fake units need no systemd, so they stay out of the user's own runtime directory. Socket
        // paths leave no room for another directory in here.
        let runtime_home = if options.target.is_fake() {
            root.path().to_owned()
        } else {
            let own = std::env::var_os("XDG_RUNTIME_DIR");
            own.context("guests need XDG_RUNTIME_DIR and a systemd of the user")?
                .into()
        };
        let mut instance = Self {
            runtime: runtime_home.join("roost").join(name.as_str()),
            runtime_home,
            name,
            root,
            state,
            options,
            failpoints: String::new(),
            authority: OnceCell::new(),
            daemon: None,
            relay: None,
        };
        instance.start_daemon().await?;
        if instance.options.relay {
            instance.start_relay().await?;
        }
        Ok(instance)
    }

    /// Unique, and always begins with `roost-test-`.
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

    /// Runs the CLI against this instance.
    pub async fn roost(&self, args: &[&str]) -> anyhow::Result<Output> {
        self.run(args, None).await
    }

    /// Runs the CLI, and answers what it asks.
    pub async fn roost_answered(&self, args: &[&str], answer: &str) -> anyhow::Result<Output> {
        self.run(args, Some(answer)).await
    }

    async fn run(&self, args: &[&str], answer: Option<&str>) -> anyhow::Result<Output> {
        Ok(roost(self.roost_command(), args, answer).await?)
    }

    pub fn roost_command(&self) -> Command {
        let mut command = crate::client_env::command(self.root.path());
        // `vm ssh` runs the ssh that it finds there.
        command
            .env("ROOST_INSTANCE", self.name.as_str())
            .env("XDG_RUNTIME_DIR", &self.runtime_home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }

    fn daemon(&mut self) -> anyhow::Result<&mut Child> {
        self.daemon.as_mut().context("roostd is not running")
    }

    pub fn daemon_pid(&self) -> anyhow::Result<u32> {
        let daemon = self.daemon.as_ref().context("roostd is not running")?;
        Ok(daemon.id())
    }

    /// SIGKILL, as in a crash. VMs must not notice.
    pub async fn kill_daemon(&mut self) -> anyhow::Result<()> {
        self.daemon()?.kill()?;
        self.wait_for_exit().await?;
        Ok(())
    }

    /// Asks roostd to stop, as systemd does.
    pub async fn stop_daemon(&mut self) -> anyhow::Result<()> {
        let pid = Pid::from_child(self.daemon()?);
        kill_process(pid, Signal::TERM)?;
        let status = self.wait_for_exit().await?;
        ensure!(
            status.success(),
            "roostd ended with {status}\n{}",
            self.log()
        );
        Ok(())
    }

    pub async fn revive(&mut self) -> anyhow::Result<()> {
        use std::os::unix::process::ExitStatusExt as _;
        // A harness-initiated kill would let recovery pass without hitting the failpoint.
        let status = self.wait_for_exit().await?;
        ensure!(
            status.signal() == Some(Signal::ABORT.as_raw()),
            "expected a failpoint abort, got {status}"
        );
        self.set_failpoints("");
        self.start_daemon().await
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
                "roostd does not end\n{}",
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
        ensure!(self.daemon.is_none(), "roostd is running already");
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.log_file())?;
        // The Unix API can answer before the configured UDP listener binds.
        let notify = tempfile::tempdir_in(self.root.path())?;
        let notify_path = notify.path().join("ready");
        let ready = UnixDatagram::bind(&notify_path)?;
        ready.set_nonblocking(true)?;
        // Writing the core of a daemon that a failpoint ends can take half a minute.
        let Rlimit { maximum, .. } = getrlimit(Resource::Core);
        let current = Some(0);
        setrlimit(Resource::Core, Rlimit { current, maximum })?;
        let target = self.options.target;
        let backend = match target {
            Target::Fake | Target::FakeArm64 => "fake",
            Target::Qemu => "qemu",
        };
        let guests: Option<OsString> = (!target.is_fake()).then(|| bundle().into());
        let daemon = Command::new(bin("roostd"))
            .args(["--instance", self.name.as_str(), "--backend", backend])
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_home)
            .env("NOTIFY_SOCKET", &notify_path)
            .envs(nix_directory().map(|directory| ("PATH", directory)))
            .env("ROOST_FAILPOINTS", &self.failpoints)
            .envs((target == Target::FakeArm64).then_some(("ROOST_TEST_ARM64", "1")))
            .envs(guests.map(|bundle| ("ROOST_BUNDLE", bundle)))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("starting roostd")?;
        self.daemon = Some(daemon);
        let deadline = Instant::now() + PATIENCE;
        let occupied = format!("ERRNO={}", Errno::ADDRINUSE.raw_os_error());
        let mut collision = false;
        loop {
            // A listener error can still be queued when we first notice the daemon has exited.
            let status = self.daemon()?.try_wait()?;
            let mut message = [0; 128];
            match ready.recv(&mut message) {
                Ok(len) => {
                    for field in message[..len].split(|byte| *byte == b'\n') {
                        if field == b"READY=1" && status.is_none() {
                            return Ok(());
                        }
                        if field == occupied.as_bytes() {
                            collision = true;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            if let Some(status) = status {
                self.daemon = None;
                let message = format!("roostd ended with {status}\n{}", self.log());
                if collision {
                    return Err(Errno::ADDRINUSE).context(message);
                }
                bail!(message);
            }
            ensure!(
                Instant::now() < deadline,
                "roostd is not ready\n{}",
                self.log()
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn log_file(&self) -> PathBuf {
        self.root.path().join("roostd.log")
    }

    /// What roostd wrote so far.
    pub fn log(&self) -> String {
        fs::read_to_string(self.log_file()).unwrap_or_default()
    }

    /// Makes this node the relay of its fleet. In plain HTTP, because it only serves this machine.
    async fn start_relay(&mut self) -> anyhow::Result<()> {
        let port = free_tcp_port()?;
        let url = format!("http://127.0.0.1:{port}");
        crate::fleet::use_relay(&self.client().await?, &url, port).await?;
        let config = self.state.join("relay/config.toml");
        let deadline = Instant::now() + PATIENCE;
        while !config.exists() {
            ensure!(
                Instant::now() < deadline,
                "roostd does not describe the relay\n{}",
                self.log()
            );
            sleep(Duration::from_millis(20)).await;
        }
        if self.options.target.is_fake() {
            let log = File::options()
                .create(true)
                .append(true)
                .open(self.log_file())?;
            let relay = Command::new(bin("roost-relay"))
                .arg("--config")
                .arg(&config)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()
                .context("starting roost-relay")?;
            self.relay = Some(relay);
        }
        while tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
        {
            ensure!(
                Instant::now() < deadline,
                "the relay does not listen\n{}",
                self.log()
            );
            sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Units, processes, sockets and directories that still exist. Empty after a clean shutdown.
    pub fn leftovers(&self) -> anyhow::Result<Vec<String>> {
        let mut found = Vec::new();
        let processes = [&self.daemon, &self.relay].into_iter().flatten();
        found.extend(processes.map(|process| format!("process {}", process.id())));
        let socket = self.api_socket();
        if socket.try_exists()? {
            found.push(socket.display().to_string());
        }
        let prefix = format!("roost-{}-", self.name);
        for directory in [
            self.runtime_home.join("systemd/user"),
            self.runtime.join("vm"),
            self.state.join("vm"),
            self.state.join("pools/default/volumes"),
        ] {
            let entries = match fs::read_dir(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                entries => entries?,
            };
            for entry in entries {
                let entry = entry?;
                // The user has other units, which are none of our business.
                let is_unit = directory.ends_with("systemd/user");
                if !is_unit || entry.file_name().to_string_lossy().starts_with(&prefix) {
                    found.push(entry.path().display().to_string());
                }
            }
        }
        if !self.options.target.is_fake() {
            let units = format!("{prefix}*");
            let list = ["list-units", "--all", "--plain", "--no-legend", &units];
            let output = Command::new("systemctl")
                .arg("--user")
                .args(list)
                .output()?;
            ensure!(
                output.status.success(),
                "cannot verify unit cleanup: {output:?}"
            );
            let units = String::from_utf8_lossy(&output.stdout);
            found.extend(units.lines().map(str::to_owned));
        }
        Ok(found)
    }

    /// VMs do not end with roostd, so a test that fails leaves them running.
    fn remove_guests(&self) -> anyhow::Result<()> {
        if self.options.target.is_fake() {
            return Ok(());
        }
        let units = format!("roost-{}-*", self.name);
        let systemctl = |args: &[&str]| Command::new("systemctl").arg("--user").args(args).output();
        systemctl(&["kill", "--signal=KILL", &units])?;
        systemctl(&["stop", &units])?;
        systemctl(&["reset-failed", &units])?;
        let directory = self.runtime_home.join("systemd/user");
        let prefix = format!("roost-{}-", self.name);
        for entry in fs::read_dir(&directory).into_iter().flatten() {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if !name.starts_with(&prefix) {
                continue;
            }
            if path.is_dir() && !path.is_symlink() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        systemctl(&["daemon-reload"])?;
        match fs::remove_dir_all(&self.runtime) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        for mut process in [self.daemon.take(), self.relay.take()]
            .into_iter()
            .flatten()
        {
            let _ = process.kill();
            let _ = process.wait();
        }
        if let Err(error) = self.remove_guests() {
            eprintln!("{} leaves something behind: {error:#}", self.name);
        }
        if std::thread::panicking() {
            eprintln!("{} said:\n{}", self.name, self.log());
        }
    }
}

/// All that roostd may find by name: it protects the guests' programs from garbage collection.
fn nix_directory() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .find(|directory| directory.join("nix-store").is_file())
}
