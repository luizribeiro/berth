use std::{convert::Infallible, sync::Arc};

use anyhow::{Context, bail};
use async_trait::async_trait;
use berth_auth::Signer as _;
use berth_fleet_core::NodeAddr;
use berth_host::FakeEffects;
use berth_hostfx::{Paths, ProcessEnv};
use berth_privd_proto::HostMode;
use berth_service::{Backend, Deps, Late, NodeConfig, NodeIdentity, SystemClock};
use berth_store::Store;
use berth_transport::{Connection, DialError, Dialer, ServerLimits, UnixTransport, serve};
use berth_types::{InstanceName, Name, NodeId};
use clap::ValueEnum;
use hyper::service::service_fn;
use sd_notify::NotifyState;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};

use crate::{api::Api, keys, wiring};

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    #[arg(long, value_enum, default_value_t = Mode::User)]
    pub mode: Mode,
    /// Separates daemons of the same user. System mode has only one.
    #[arg(long, env = "BERTH_INSTANCE")]
    pub instance: Option<InstanceName>,
    #[arg(long, value_enum, default_value_t = BackendArg::Qemu)]
    pub backend: BackendArg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    User,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    Qemu,
    Ch,
    /// Runs no guests. For tests.
    Fake,
}

impl From<BackendArg> for berth_service::Backend {
    fn from(backend: BackendArg) -> Self {
        match backend {
            BackendArg::Qemu => Self::Qemu,
            BackendArg::Ch => Self::CloudHypervisor,
            BackendArg::Fake => Self::Fake,
        }
    }
}

/// Connects to no other node.
struct Alone;

#[async_trait]
impl Dialer for Alone {
    async fn dial(&self, _to: &NodeAddr) -> Result<Arc<dyn Connection>, DialError> {
        let why = "this version of berthd reaches no other node";
        Err(DialError::Unreachable(why.into()))
    }
}

pub fn main(args: RunArgs) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .with_writer(std::io::stderr)
        .init();
    if args.mode == Mode::System {
        bail!("system mode is not implemented yet");
    }
    if args.backend != BackendArg::Fake {
        bail!("only `--backend fake` is implemented yet");
    }
    let paths = Paths::new(HostMode::User, args.instance.as_ref(), &ProcessEnv)?;
    let config = NodeConfig::load(&paths.node_config())
        .with_context(|| format!("reading {}", paths.node_config().display()))?;
    check_config(&config)?;
    #[cfg(feature = "failpoints")]
    berth_service::failpoint::install(paths.state()).map_err(anyhow::Error::msg)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(paths, config, args.backend.into()))
}

/// Settings without an effect would leave a node open, or closed, that its owner believes is not.
fn check_config(config: &NodeConfig) -> anyhow::Result<()> {
    let unsupported = [
        (config.listen.iroh.is_some(), "listen.iroh"),
        (config.manifest.is_some(), "manifest"),
        (!config.fleet.admins.is_empty(), "fleet.admins"),
        (
            config.fleet.join_token_file.is_some(),
            "fleet.joinTokenFile",
        ),
    ];
    match unsupported.into_iter().find(|(set, _)| *set) {
        Some((_, name)) => bail!("{name} is not implemented yet"),
        None => Ok(()),
    }
}

async fn run(paths: Paths, config: NodeConfig, backend: Backend) -> anyhow::Result<()> {
    let host = FakeEffects::new(paths.clone())?;
    // Also keeps a second daemon away from this state.
    let store = Store::open(&paths.database())
        .with_context(|| format!("opening {}", paths.database().display()))?;
    let keys = keys::load_or_create(&paths)?;
    let deps = Deps {
        store,
        host: Arc::new(host),
        clock: Arc::new(SystemClock::default()),
        node: NodeIdentity {
            id: NodeId::from_digest(&keys.signer.public().digest()),
            name: config.name.clone().unwrap_or_else(host_name),
            signer: Arc::new(keys.signer),
            transport_key: keys.transport,
        },
        config: Arc::new(config),
        backend,
        late: Late::default(),
    };
    let node = deps.node.id;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    wiring::wire(&deps, Arc::new(Alone)).await?;
    let api = Arc::new(Api::new(deps).await?);
    let socket = paths.api_socket();
    let listener = UnixTransport::bind(&socket, 0o600)
        .with_context(|| format!("listening on {}", socket.display()))?;
    tracing::info!(%node, socket = %socket.display(), "ready");
    if let Err(error) = sd_notify::notify(&[NotifyState::Ready]) {
        tracing::warn!(%error, "cannot tell systemd that berthd is ready");
    }
    let stop = async {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    let service = service_fn(move |request| {
        let api = api.clone();
        async move { Ok::<_, Infallible>(api.respond(request).await) }
    });
    serve(&listener, service, ServerLimits::default(), stop).await;
    drop(listener);
    std::fs::remove_file(&socket).with_context(|| format!("removing {}", socket.display()))?;
    Ok(())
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
    use super::*;

    #[test]
    fn a_setting_without_an_effect_is_refused() {
        assert!(check_config(&NodeConfig::default()).is_ok());
        for text in [
            "listen = { iroh = \"127.0.0.1:0\" }",
            "manifest = \"/etc/berth/manifest.json\"",
            "fleet = { joinTokenFile = \"/run/token\" }",
        ] {
            assert!(check_config(&NodeConfig::parse(text).unwrap()).is_err());
        }
    }
}
