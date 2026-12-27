use std::{collections::BTreeSet, convert::Infallible, path::Path, sync::Arc};

use anyhow::{Context, bail};
use berth_auth::Signer as _;
use berth_host::{FakeEffects, HostEffects, PrivdClient, UserEffects};
use berth_hostfx::{Bundle, Paths, ProcessEnv, prepare_user};
#[cfg(not(target_os = "macos"))]
use berth_hostfx::{Executor, Systemctl};
use berth_privd_proto::HostMode;
use berth_service::{Backend, Deps, Late, NodeConfig, NodeIdentity, SystemClock};
use berth_store::Store;
use berth_transport::{ServerLimits, UnixTransport, serve};
use berth_types::{InstanceName, LogLevel, Name, NodeId, VmId};
use clap::ValueEnum;
use hyper::service::service_fn;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use sd_notify::NotifyState;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, filter::LevelFilter};

use crate::{api::Api, keys, network::Network, seats::Seats, wiring};

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    #[arg(long, value_enum, default_value_t = Mode::User)]
    pub mode: Mode,
    /// Separates daemons of the same user. System mode has only one.
    #[arg(long, env = "BERTH_INSTANCE")]
    pub instance: Option<InstanceName>,
    /// Repeat or use a comma-separated list. Earlier backends win a tie.
    #[arg(long = "backend", value_enum, value_delimiter = ',', default_value = DEFAULT_BACKEND)]
    pub backends: Vec<BackendArg>,
}

const DEFAULT_BACKEND: &str = if cfg!(target_os = "macos") {
    "vz"
} else {
    "qemu"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    User,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// Direct ARM64 Linux boot with Virtualization.framework on Apple Silicon.
    Vz,
    Qemu,
    Ch,
    /// Runs no guests. For tests.
    Fake,
}

impl From<BackendArg> for Backend {
    fn from(backend: BackendArg) -> Self {
        match backend {
            BackendArg::Vz => Self::Vz,
            BackendArg::Qemu => Self::Qemu,
            BackendArg::Ch => Self::CloudHypervisor,
            BackendArg::Fake => Self::Fake,
        }
    }
}

/// The usual limit is far below the maximum for the sake of old programs that use `select`. A console,
/// a port or a request of a guest takes a file each, for all VMs together.
fn allow_many_files() {
    let Rlimit { maximum, .. } = getrlimit(Resource::Nofile);
    let limit = Rlimit {
        current: maximum,
        maximum,
    };
    if let Err(error) = setrlimit(Resource::Nofile, limit) {
        tracing::warn!(%error, "cannot raise the limit of open files");
    }
}

/// What the libraries say below `info` would hide everything else. `RUST_LOG` can name them.
fn default_log(level: LogLevel) -> String {
    format!("{},berth={level}", level.min(LogLevel::Info))
}

fn log_filter(level: Option<LogLevel>, by_hand: Option<&str>) -> EnvFilter {
    let of_file = default_log(level.unwrap_or(LogLevel::Info));
    let by_hand = by_hand.filter(|text| !text.is_empty());
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse_lossy(by_hand.unwrap_or(&of_file))
}

fn enabled(mode: HostMode, args: Vec<BackendArg>) -> anyhow::Result<Vec<Backend>> {
    if args.is_empty() {
        bail!("enable at least one backend");
    }
    if args.len() > 1 && args.contains(&BackendArg::Fake) {
        bail!("the fake backend uses a simulated host and must run alone");
    }
    let mut backends = Vec::new();
    for arg in args {
        let backend = Backend::from(arg);
        if backends.contains(&backend) {
            bail!("each backend may be enabled only once");
        }
        match backend {
            Backend::Vz
                if !cfg!(all(target_os = "macos", target_arch = "aarch64"))
                    || mode != HostMode::User =>
            {
                bail!("vz requires Apple Silicon macOS in user mode")
            }
            Backend::Qemu
                if cfg!(target_os = "macos")
                    && (!cfg!(target_arch = "aarch64") || mode != HostMode::User) =>
            {
                bail!("QEMU on macOS requires Apple Silicon in user mode")
            }
            Backend::CloudHypervisor => bail!("the Cloud Hypervisor backend is not implemented"),
            _ => backends.push(backend),
        }
    }
    Ok(backends)
}

pub fn main(args: RunArgs) -> anyhow::Result<()> {
    let mode = match args.mode {
        Mode::User => HostMode::User,
        Mode::System => HostMode::System,
    };
    let backends = enabled(mode, args.backends)?;
    let paths = Paths::new(mode, args.instance.as_ref(), &ProcessEnv)?;
    let config = if paths.requires_node_config() {
        NodeConfig::load_required(&paths.node_config())
    } else {
        NodeConfig::load(&paths.node_config())
    }
    .with_context(|| format!("reading {}", paths.node_config().display()))?;
    let by_hand = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    tracing_subscriber::fmt()
        .with_env_filter(log_filter(config.log, by_hand.as_deref()))
        .with_writer(std::io::stderr)
        .init();
    allow_many_files();
    let (store, host) = open(&paths, &backends)?;
    #[cfg(feature = "failpoints")]
    berth_service::failpoint::install(paths.state()).map_err(anyhow::Error::msg)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            run(paths, config, backends, store, host.clone()).await?;
            host.release().await.context("cleaning up")
        })
}

/// The store comes first, because it keeps a second daemon away, and that one must not touch the
/// units of the first.
fn open(paths: &Paths, backends: &[Backend]) -> anyhow::Result<(Store, Arc<dyn HostEffects>)> {
    check_database(paths)?;
    if paths.mode() == HostMode::User {
        prepare_user(paths)?;
    }
    let store = Store::open(&paths.database())
        .with_context(|| format!("opening {}", paths.database().display()))?;
    Ok((store, host(paths, backends)?))
}

/// Only the tests have backups of VMs that are pretended. berthd itself comes without what encrypts
/// them.
fn pretended(paths: Paths) -> anyhow::Result<FakeEffects> {
    let host = FakeEffects::new(paths)?;
    #[cfg(feature = "failpoints")]
    let host = if std::env::var_os("BERTH_TEST_ARM64").is_some() {
        host.with_arch(berth_types::Arch::Aarch64)
    } else {
        host
    };
    #[cfg(feature = "failpoints")]
    host.play_archive(berth_archive::pretend::Pretend);
    Ok(host)
}

/// The only choice of how this process changes the host.
fn host(paths: &Paths, backends: &[Backend]) -> anyhow::Result<Arc<dyn HostEffects>> {
    let paths = paths.clone();
    Ok(match (paths.mode(), backends) {
        (HostMode::User, [Backend::Fake]) => Arc::new(pretended(paths)?),
        (HostMode::System, [Backend::Fake]) => bail!("the fake backend is only for user mode"),
        (HostMode::System, _) => Arc::new(PrivdClient::new(paths)),
        (HostMode::User, _) => {
            let bundle = std::env::var_os("BERTH_BUNDLE").context("BERTH_BUNDLE is not set")?;
            let bundle = Bundle::load(Path::new(&bundle))?;
            #[cfg(target_os = "macos")]
            {
                Arc::new(UserEffects::vz(paths, bundle)?)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let units = Systemctl {
                    user: true,
                    bin: bundle.systemctl()?.to_owned(),
                };
                Arc::new(UserEffects::new(Executor::new(paths, bundle, units))?)
            }
        }
    })
}

/// In system mode the socket is for everybody, and the API asks who they are.
const fn socket_mode(mode: HostMode) -> u32 {
    match mode {
        HostMode::User => 0o600,
        HostMode::System => 0o666,
    }
}

/// The accounts that could stop this process anyway.
fn trusted(config: &NodeConfig) -> BTreeSet<u32> {
    let mut trusted = config.local_admins.clone();
    trusted.extend([0, rustix::process::geteuid().as_raw()]);
    trusted
}

/// An empty database in place of a lost one would forget every VM, and leave their disks behind.
fn check_database(paths: &Paths) -> anyhow::Result<()> {
    let database = paths.database();
    if database.try_exists().unwrap_or(true) {
        return Ok(());
    }
    let vms = paths.vms();
    let entries = std::fs::read_dir(&vms).into_iter().flatten().flatten();
    let known = entries.filter_map(|entry| entry.file_name().to_str()?.parse::<VmId>().ok());
    match known.count() {
        0 => Ok(()),
        count => bail!(
            "the database {database} is gone, and {vms} holds {count} VMs that only it knows; put \
             it back from a copy, or give them up with `touch {database}`",
            database = database.display(),
            vms = vms.display()
        ),
    }
}

async fn run(
    paths: Paths,
    config: NodeConfig,
    backends: Vec<Backend>,
    store: Store,
    host: Arc<dyn HostEffects>,
) -> anyhow::Result<()> {
    let keys = keys::load_or_create(&paths)?;
    let network = Arc::new(Network::new(keys.secret, &config));
    let deps = Deps {
        store,
        host,
        clock: Arc::new(SystemClock::default()),
        node: NodeIdentity {
            id: NodeId::from_digest(&keys.signer.public().digest()),
            name: config.name.clone().unwrap_or_else(host_name),
            signer: Arc::new(keys.signer),
            transport_key: keys.transport,
        },
        config: Arc::new(config),
        backends,
        late: Late::default(),
    };
    let node = deps.node.id;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let guests = wiring::wire(&deps, network.clone()).await?;
    let api = Arc::new(Api::new(deps.clone()).await?);
    let service = service_fn(move |request| {
        let api = api.clone();
        async move { Ok::<_, Infallible>(api.respond(request).await) }
    });

    let socket = paths.api_socket();
    let local = UnixTransport::bind(&socket, socket_mode(paths.mode()))
        .with_context(|| format!("listening on {}", socket.display()))?;
    // Each has its own limit of connections, so guests and other machines cannot keep the
    // administrator out.
    let limits = ServerLimits::default();
    let local = Seats::new(Arc::new(local), trusted(&deps.config), limits);
    let guests = Seats::new(guests, BTreeSet::new(), limits);
    let stop = CancellationToken::new();
    let doors = async {
        let local = serve(&local, service.clone(), limits, stop.cancelled());
        let remote = async {
            let listener = tokio::select! {
                listener = network.listener() => listener,
                () = stop.cancelled() => None,
            };
            if let Some(listener) = listener {
                let listener = Seats::new(listener, BTreeSet::new(), limits);
                serve(&listener, service.clone(), limits, stop.cancelled()).await;
            }
        };
        let guests = serve(&guests, service.clone(), limits, stop.cancelled());
        tokio::join!(local, remote, guests);
    };
    let ready = async {
        // Whoever waits for this node to be ready may want to connect from elsewhere.
        if deps.config.listen.iroh.is_some() {
            network.listener().await;
        }
        tracing::info!(%node, socket = %socket.display(), "ready");
        if let Err(error) = sd_notify::notify(&[NotifyState::Ready]) {
            tracing::warn!(%error, "cannot tell systemd that berthd is ready");
        }
        std::future::pending::<()>().await;
    };
    let ended = async {
        let ended = tokio::select! {
            _ = terminate.recv() => Ok(()),
            _ = interrupt.recv() => Ok(()),
            ended = network.run(&deps) => ended,
            () = ready => Ok(()),
        };
        deps.late.leave();
        stop.cancel();
        ended
    };
    let ((), ended) = tokio::join!(doors, ended);
    network.close().await;
    if let Err(problem) = deps.late.access()?.flush_audit().await {
        let detail = problem.detail;
        tracing::error!(detail, "the last refusals are not in the audit log");
    }
    drop(local);
    std::fs::remove_file(&socket).with_context(|| format!("removing {}", socket.display()))?;
    ended
}

/// The first label of the host's name, as far as it can be a name in berth.
fn host_name() -> Name {
    let uname = rustix::system::uname();
    let host = uname.nodename().to_string_lossy().to_lowercase();
    let label = host.split('.').next().unwrap_or_default();
    let parsed = label.parse().or_else(|_| "node".parse());
    parsed.unwrap_or_else(|_| Name::default_project())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn invalid_backend_combinations_are_refused_before_opening_a_host() {
        use BackendArg::{Fake, Qemu};
        for backends in [vec![], vec![Fake, Qemu], vec![Qemu, Fake], vec![Qemu, Qemu]] {
            assert!(enabled(HostMode::User, backends).is_err());
        }
        assert_eq!(
            enabled(HostMode::User, vec![Fake]).unwrap(),
            [Backend::Fake]
        );
    }

    #[test]
    fn vz_requires_an_apple_silicon_user_session() {
        let pair = || vec![BackendArg::Qemu, BackendArg::Vz];
        assert!(enabled(HostMode::System, pair()).is_err());
        let user = enabled(HostMode::User, pair());
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(user.unwrap(), [Backend::Qemu, Backend::Vz]);
        } else {
            assert!(user.is_err());
        }
    }

    #[test]
    fn a_lost_database_is_not_replaced_while_there_are_vms() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(HostMode::System, None, &ProcessEnv).unwrap();
        let paths = paths.under(dir.path());
        check_database(&paths).unwrap();
        let vm = VmId::new(berth_types::UnixMillis(0), [0; 10]);
        std::fs::create_dir_all(paths.vm_state(&vm)).unwrap();
        let error = check_database(&paths).unwrap_err().to_string();
        assert!(error.contains("holds 1 VMs"), "{error}");

        std::fs::create_dir_all(paths.daemon()).unwrap();
        std::fs::write(paths.database(), "").unwrap();
        check_database(&paths).unwrap();
        drop(Store::open(&paths.database()).unwrap());
    }

    #[test]
    fn the_file_says_what_is_logged_unless_somebody_looks_for_a_mistake() {
        let filter = |level, by_hand| log_filter(level, by_hand).to_string();
        for (level, expected) in [
            (None, "berth=info,info"),
            (Some(LogLevel::Error), "berth=error,error"),
            (Some(LogLevel::Trace), "berth=trace,info"),
        ] {
            assert_eq!(filter(level, None), expected);
            assert_eq!(filter(level, Some("")), expected);
        }
        let by_hand = filter(Some(LogLevel::Error), Some("berth_node=trace"));
        assert_eq!(by_hand, "berth_node=trace");
    }

    #[test]
    fn only_the_socket_of_the_whole_system_is_for_other_users() {
        assert_eq!(socket_mode(HostMode::User), 0o600);
        assert_eq!(socket_mode(HostMode::System), 0o666);
    }

    #[test]
    fn the_limit_of_open_files_is_raised() {
        let Rlimit { maximum, .. } = getrlimit(Resource::Nofile);
        let low = Rlimit {
            current: Some(256),
            maximum,
        };
        setrlimit(Resource::Nofile, low).unwrap();
        allow_many_files();
        assert_eq!(getrlimit(Resource::Nofile).current, maximum);
    }

    #[test]
    fn a_second_daemon_changes_nothing_of_the_first() {
        // The paths of sockets are limited, so it cannot be wherever TMPDIR points.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let env = [("HOME", "h"), ("XDG_RUNTIME_DIR", "r")].map(|(name, place)| {
            let place = dir.path().join(place);
            (name.to_owned(), place.to_str().unwrap().to_owned())
        });
        let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
        let _first = open(&paths, &[Backend::Fake]).unwrap();
        // What the fake host puts there at its start.
        let program = paths.daemon().join("qemu");
        std::fs::write(&program, "of the first").unwrap();
        let error = open(&paths, &[Backend::Fake]).err().unwrap();
        let in_use = error.downcast_ref::<berth_store::StoreError>();
        assert!(
            matches!(in_use, Some(berth_store::StoreError::InUse)),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "of the first");
    }

    #[test]
    fn a_host_is_never_changed_without_the_programs_for_it() {
        let paths = Paths::new(HostMode::System, None, &ProcessEnv).unwrap();
        assert!(host(&paths, &[Backend::Fake]).is_err());
    }
}
