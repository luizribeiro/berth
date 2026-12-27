use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use berth_fleet_core::{HelloAudience, RelayRecord};
use berth_transport::{ALPN, DialError, HelloSource};
use berth_types::{Millis, UnixMillis};
use iroh::{
    Endpoint, NetReportConfig, RelayConfig, RelayMap, RelayMode, RelayProtocolVersion, RelayUrl,
    SecretKey, Watcher,
    endpoint::{BindError, PortmapperConfig, QuicTransportConfig, RelayStatus, VarInt, presets},
};
use tokio::{sync::Notify, time::timeout};

use crate::{PathPolicy, names::Names};

/// Streams that a peer may have open at once. Consoles and event streams stay open for long.
pub(crate) const MAX_STREAMS: VarInt = VarInt::from_u32(256);

/// What one connection may keep in memory in each direction, however many streams it has.
const WINDOW: u32 = 16 << 20;

/// A token this close to its end may be too old when it arrives.
const TOKEN_MARGIN: Millis = Millis(5_000);

fn now() -> UnixMillis {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    UnixMillis(since.as_millis().try_into().unwrap_or(u64::MAX))
}

pub(crate) struct Settings {
    pub(crate) key: SecretKey,
    pub(crate) paths: PathPolicy,
    pub(crate) bind: Option<SocketAddr>,
    pub(crate) accepts: bool,
    pub(crate) hello: Arc<dyn HelloSource>,
    pub(crate) names: Names,
}

impl Settings {
    pub(crate) fn id(&self) -> [u8; 32] {
        *self.key.public().as_bytes()
    }

    /// The relay with a fresh token, and when that token ends.
    fn relay(&self, url: &RelayUrl) -> (Arc<RelayConfig>, Option<UnixMillis>) {
        let config = RelayConfig::new(url.clone(), None);
        let hello = (self.hello).hello(&self.id(), HelloAudience::Relay(url.to_string()));
        match hello {
            Some(hello) => {
                let ends = hello.peek_unverified().map_or(UnixMillis(0), |it| it.exp);
                let config = config.with_auth_token(hello.to_token());
                (Arc::new(config), Some(ends))
            }
            None => (Arc::new(config), None),
        }
    }
}

/// Relays that are in use, with their URL as iroh writes it.
pub(crate) fn usable(relays: &[RelayRecord]) -> Vec<RelayUrl> {
    let enabled = relays.iter().filter(|relay| !relay.disabled);
    enabled
        .filter_map(|relay| {
            let url = relay.url.parse();
            url.inspect_err(|error| {
                tracing::warn!(relay = %relay.name, %error, "ignoring a relay with a bad URL");
            })
            .ok()
        })
        .collect()
}

pub(crate) fn transport_config(incoming_streams: VarInt) -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(incoming_streams)
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .datagram_receive_buffer_size(None)
        .receive_window(VarInt::from_u32(WINDOW))
        .send_window(WINDOW.into())
        .build()
}

/// An endpoint and the relays it has been told about.
pub(crate) struct Link {
    endpoint: Endpoint,
    /// When the token for each relay ends, if it needs one.
    relays: tokio::sync::Mutex<BTreeMap<RelayUrl, Option<UnixMillis>>>,
}

impl Link {
    async fn open(settings: &Settings, relays: &[RelayUrl]) -> Result<Self, DialError> {
        let config = |error: &dyn std::fmt::Display| DialError::Config(error.to_string());
        let mut tokens = BTreeMap::new();
        let map = RelayMap::empty();
        for url in relays {
            let (relay, ends) = settings.relay(url);
            map.insert(url.clone(), relay);
            tokens.insert(url.clone(), ends);
        }
        // The probe for captive portals asks port 80 of the relay's host, which is not ours.
        let mut probes = NetReportConfig::default();
        probes.captive_portal_check = false;
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(settings.key.clone())
            .relay_mode(RelayMode::Custom(map))
            // Relays that speak V3 bind the client's signature to their own URL.
            .min_relay_protocol_version(RelayProtocolVersion::V3)
            .dns_resolver(settings.names.resolver())
            .net_report_config(probes)
            // Asking the router to open a port is not berth's decision.
            .portmapper_config(PortmapperConfig::Disabled)
            .transport_config(transport_config(MAX_STREAMS));
        if settings.accepts {
            builder = builder.alpns(vec![ALPN.to_vec()]);
        }
        if settings.paths == PathPolicy::RelayOnly {
            builder = builder.clear_ip_transports();
        } else if let Some(address) = settings.bind {
            builder = builder
                .clear_ip_transports()
                .bind_addr(address)
                .map_err(|error| config(&error))?;
        }
        Ok(Self {
            endpoint: builder.bind().await.map_err(|error| match error {
                BindError::Sockets { source, .. } => DialError::Io(source),
                error => config(&error),
            })?,
            relays: tokens.into(),
        })
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) fn home_relays(&self) -> impl Watcher<Value = Vec<RelayStatus>> + use<> {
        self.endpoint.home_relay_status()
    }

    fn is_connected(&self) -> bool {
        let relays = self.home_relays().get();
        relays.iter().any(RelayStatus::is_connected)
    }

    /// Adds relays that are missing, and new tokens for those whose token is over.
    pub(crate) async fn add_relays(&self, settings: &Settings, relays: &[RelayUrl]) {
        let mut known = self.relays.lock().await;
        for url in relays {
            if known.get(url).is_some_and(|ends| !is_over(*ends)) {
                continue;
            }
            let (relay, ends) = settings.relay(url);
            self.endpoint.insert_relay(url.clone(), relay).await;
            known.insert(url.clone(), ends);
        }
    }

    async fn keep_relays(&self, relays: &[RelayUrl]) {
        let mut known = self.relays.lock().await;
        let gone: Vec<_> = (known.keys())
            .filter(|url| !relays.contains(url))
            .cloned()
            .collect();
        for url in gone {
            self.endpoint.remove_relay(&url).await;
            known.remove(&url);
        }
    }

    async fn has_old_tokens(&self) -> bool {
        self.relays.lock().await.values().any(|ends| is_over(*ends))
    }
}

fn is_over(ends: Option<UnixMillis>) -> bool {
    ends.is_some_and(|ends| ends <= now().after(TOKEN_MARGIN))
}

impl Drop for Link {
    fn drop(&mut self) {
        if self.endpoint.is_closed() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let endpoint = self.endpoint.clone();
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

/// The endpoint in use. A client gets another one with the same key when its relay forgot it,
/// because iroh keeps offering a relay the token of the first attempt.
pub(crate) struct Links {
    settings: Settings,
    configured: Mutex<Vec<RelayRecord>>,
    changed: Notify,
    current: tokio::sync::Mutex<Arc<Link>>,
}

impl Links {
    pub(crate) async fn new(settings: Settings, relays: &[RelayRecord]) -> Result<Self, DialError> {
        settings.names.replace(relays);
        let link = Link::open(&settings, &usable(relays)).await?;
        Ok(Self {
            settings,
            configured: Mutex::new(relays.to_vec()),
            changed: Notify::new(),
            current: tokio::sync::Mutex::new(Arc::new(link)),
        })
    }

    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(crate) fn configured(&self) -> Vec<RelayRecord> {
        let relays = self.configured.lock();
        relays.unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(crate) async fn current(&self) -> Arc<Link> {
        self.current.lock().await.clone()
    }

    pub(crate) fn set_relays(&self, relays: &[RelayRecord]) {
        self.settings.names.replace(relays);
        *self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = relays.to_vec();
        self.changed.notify_one();
    }

    /// Runs as long as the transport, because changing an endpoint's relays takes a while.
    pub(crate) async fn follow_relays(&self) {
        loop {
            self.changed.notified().await;
            let relays = usable(&self.configured());
            let link = self.current().await;
            link.add_relays(&self.settings, &relays).await;
            link.keep_relays(&relays).await;
        }
    }

    /// An endpoint that these relays would let in.
    pub(crate) async fn ready(&self, relays: &[RelayUrl]) -> Arc<Link> {
        let mut current = self.current.lock().await;
        // Listeners need no token, and cannot move to another endpoint.
        if !self.settings.accepts && current.has_old_tokens().await && !current.is_connected() {
            let mut all = usable(&self.configured());
            all.extend(relays.iter().cloned());
            all.sort();
            all.dedup();
            match Link::open(&self.settings, &all).await {
                Ok(link) => *current = Arc::new(link),
                Err(error) => tracing::warn!(%error, "keeping an endpoint with old tokens"),
            }
        }
        let link = current.clone();
        drop(current);
        link.add_relays(&self.settings, relays).await;
        link
    }
}

/// Resolves with the reason once every home relay has refused this endpoint for a while. A relay
/// may hear of a new device a little later than the device itself.
pub(crate) async fn refused_by_relays(link: &Link, patience: Duration) -> String {
    let mut watcher = link.home_relays();
    let refusal = |relays: &[RelayStatus]| {
        let reasons: Option<Vec<_>> = relays.iter().map(refusal).collect();
        reasons.filter(|reasons| !reasons.is_empty())
    };
    loop {
        if refusal(&watcher.get()).is_some() {
            let relented = async {
                while refusal(&watcher.get()).is_some() {
                    if watcher.updated().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            };
            if timeout(patience, relented).await.is_err()
                && let Some(reasons) = refusal(&watcher.get())
            {
                return reasons.join("; ");
            }
        } else if watcher.updated().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn refusal(relay: &RelayStatus) -> Option<String> {
    if let Some(reason) = relay.auth_denied_reason() {
        return Some(format!("the relay {}: {reason}", relay.url()));
    }
    let foreign = relay.is_protocol_incompatible();
    foreign.then(|| format!("the relay {} runs another version of berth", relay.url()))
}

/// What is wrong with the relays of a node, for errors that would be just a timeout.
pub(crate) fn relay_trouble(link: &Link, relays: &[RelayUrl]) -> Option<String> {
    let home = link.home_relays().get();
    if home.iter().any(RelayStatus::is_connected) {
        return None;
    }
    let said = home.iter().find_map(|relay| {
        let error = relay.last_error()?;
        Some(format!("the relay {}: {error:#}", relay.url()))
    });
    // iroh makes none of them the home relay as long as none answers it, and gives no reason.
    said.or_else(|| {
        let relay = relays.first()?;
        Some(format!(
            "it did not answer, and neither did the relay {relay}, which is off or has no \
             certificate of a public authority"
        ))
    })
}
