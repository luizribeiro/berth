use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex, PoisonError, RwLock},
};

use berth_fleet_core::RelayRecord;
use futures_util::future::BoxFuture;
use iroh::{
    RelayUrl,
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
};
use n0_error::AnyError;

/// Resolves the hosts of the fleet's relays and refuses every other name, so that nothing in iroh
/// can ask the public DNS for anything else.
#[derive(Clone, Debug, Default)]
pub(crate) struct Names {
    /// The addresses that were given for a relay go before what DNS says.
    hosts: Arc<RwLock<BTreeMap<String, Vec<IpAddr>>>>,
    asked: Arc<Mutex<BTreeSet<String>>>,
}

/// Names that are remembered. More than this means that something is badly wrong already.
const MAX_ASKED: usize = 256;

impl Names {
    pub(crate) fn resolver(&self) -> DnsResolver {
        DnsResolver::custom(self.clone())
    }

    pub(crate) fn add<'a>(&self, relays: impl IntoIterator<Item = &'a RelayRecord>) {
        let mut hosts = self.hosts.write().unwrap_or_else(PoisonError::into_inner);
        hosts.extend(relays.into_iter().filter_map(host));
    }

    pub(crate) fn replace<'a>(&self, relays: impl IntoIterator<Item = &'a RelayRecord>) {
        *self.hosts.write().unwrap_or_else(PoisonError::into_inner) =
            relays.into_iter().filter_map(host).collect();
    }

    fn hints(&self, name: &str) -> Option<Vec<IpAddr>> {
        let hosts = self.hosts.read().unwrap_or_else(PoisonError::into_inner);
        hosts.get(&canonical(name)).cloned()
    }

    fn note(&self, name: &str) {
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        if asked.len() < MAX_ASKED {
            asked.insert(canonical(name));
        }
    }

    pub(crate) fn asked(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.iter().cloned().collect()
    }

    async fn lookup(self, name: String) -> io::Result<Vec<IpAddr>> {
        self.note(&name);
        let Some(hints) = self.hints(&name) else {
            tracing::warn!(name, "refused to resolve a name that is not a relay's");
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{name} is not the host of a relay of this fleet"),
            ));
        };
        if !hints.is_empty() {
            return Ok(hints);
        }
        // The system's resolver also honours /etc/hosts and a VPN's split DNS.
        let found = tokio::net::lookup_host((canonical(&name), 0)).await?;
        Ok(found.map(|address| address.ip()).collect())
    }
}

fn host(relay: &RelayRecord) -> Option<(String, Vec<IpAddr>)> {
    if relay.disabled {
        return None;
    }
    let url: RelayUrl = relay.url.parse().ok()?;
    Some((canonical(url.host_str()?), relay.host_hints.clone()))
}

fn canonical(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn failed(error: io::Error) -> DnsError {
    AnyError::from(error).into()
}

impl Resolver for Names {
    fn lookup_ipv4(&self, host: String) -> BoxFuture<'static, Result<BoxIter<Ipv4Addr>, DnsError>> {
        let lookup = self.clone().lookup(host);
        Box::pin(async move {
            let found = lookup.await.map_err(failed)?.into_iter();
            let v4 = found.filter_map(|address| match address {
                IpAddr::V4(address) => Some(address),
                IpAddr::V6(_) => None,
            });
            Ok(Box::new(v4) as BoxIter<_>)
        })
    }

    fn lookup_ipv6(&self, host: String) -> BoxFuture<'static, Result<BoxIter<Ipv6Addr>, DnsError>> {
        let lookup = self.clone().lookup(host);
        Box::pin(async move {
            let found = lookup.await.map_err(failed)?.into_iter();
            let v6 = found.filter_map(|address| match address {
                IpAddr::V4(_) => None,
                IpAddr::V6(address) => Some(address),
            });
            Ok(Box::new(v6) as BoxIter<_>)
        })
    }

    fn lookup_txt(
        &self,
        host: String,
    ) -> BoxFuture<'static, Result<BoxIter<TxtRecordData>, DnsError>> {
        self.note(&host);
        tracing::warn!(host, "refused to look up a TXT record");
        Box::pin(async {
            Err(failed(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "berth publishes nothing in DNS",
            )))
        })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(url: &str, hints: &[IpAddr]) -> RelayRecord {
        RelayRecord {
            name: "rack".parse().unwrap(),
            url: url.into(),
            host_hints: hints.to_vec(),
            node: None,
            disabled: false,
        }
    }

    async fn v4(names: &Names, host: &str) -> Result<Vec<Ipv4Addr>, DnsError> {
        names.lookup_ipv4(host.into()).await.map(Iterator::collect)
    }

    #[tokio::test]
    async fn only_the_hosts_of_the_relays_have_an_address() {
        let hint = Ipv4Addr::new(192, 0, 2, 7);
        let names = Names::default();
        names.replace(&[relay("https://Relay.Example:8443/", &[hint.into()])]);
        for host in ["relay.example", "RELAY.example."] {
            assert_eq!(v4(&names, host).await.unwrap(), [hint]);
        }
        assert_eq!(
            names
                .lookup_ipv6("relay.example".into())
                .await
                .unwrap()
                .count(),
            0
        );
        for foreign in [
            "example",
            "evil.relay.example",
            "dns.iroh.link",
            "localhost",
        ] {
            assert!(v4(&names, foreign).await.is_err(), "{foreign}");
        }
        assert!(names.lookup_txt("_iroh.example".into()).await.is_err());
        for asked in ["relay.example", "dns.iroh.link", "_iroh.example"] {
            assert!(names.asked().contains(&asked.to_owned()), "{asked}");
        }
    }

    #[tokio::test]
    async fn a_relay_without_hints_is_resolved_by_the_system() {
        let names = Names::default();
        names.add(&[relay("http://localhost:3340", &[])]);
        assert_eq!(
            v4(&names, "localhost").await.unwrap(),
            [Ipv4Addr::LOCALHOST]
        );
        let mut disabled = relay("http://localhost:3340", &[]);
        disabled.disabled = true;
        names.replace(&[disabled]);
        assert!(v4(&names, "localhost").await.is_err());
    }
}
