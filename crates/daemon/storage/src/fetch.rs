//! Downloads for users, who must not reach through roostd what they cannot reach themselves.

use std::{collections::BTreeSet, error::Error, fmt, io, net::IpAddr, sync::Arc, time::Duration};

use reqwest::{
    Certificate, Client, ClientBuilder, Response, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::LOCATION,
    redirect::Policy,
};
use roost_api::{Problem, ProblemCode};

use crate::{
    addresses::{Nearby, is_public},
    internal,
    staging::{STALLED, Staged},
};

const CONNECT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Only what anybody on the internet can reach, and nothing in the networks of this machine.
    Public,
    /// Also this machine and its networks, for somebody who may configure the node's storage.
    Anywhere,
}

/// Refuses names that lead to a private address. The client connects to the addresses that this
/// returns, so a name cannot change its meaning in between.
struct Resolver(Reach);

#[derive(Debug)]
struct Private;

impl fmt::Display for Private {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the address is not public")
    }
}

impl Error for Private {}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let reach = self.0;
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let mut nearby = None;
            let mut allowed = Vec::new();
            for address in found {
                if reach.allows(address.ip(), &mut nearby)? {
                    allowed.push(address);
                }
            }
            if allowed.is_empty() {
                return Err(Private.into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

impl Reach {
    // One lookup may return several addresses. Only a public candidate needs the node's routes.
    fn allows(self, address: IpAddr, nearby: &mut Option<Nearby>) -> io::Result<bool> {
        if self == Self::Anywhere {
            return Ok(true);
        }
        if !is_public(address) {
            return Ok(false);
        }
        let networks = match nearby {
            Some(networks) => networks,
            None => nearby.insert(Nearby::read()?),
        };
        Ok(!networks.contains(address))
    }
}

pub struct Fetcher {
    public: Client,
    anywhere: Client,
}

/// Chooses the cryptography of every TLS connection in this process.
pub fn install_provider() {
    #[expect(deprecated, reason = "aws-lc-rs would add a large C library")]
    let provider = rustls::crypto::ring::default_provider();
    // Fails if there is one already, which is just as good.
    let _ = provider.install_default();
}

impl Fetcher {
    /// `roots` are trusted besides those of the system. Without any, there is nobody to trust.
    pub fn new(roots: &[Certificate]) -> Result<Self, Problem> {
        install_provider();
        let client = |reach| {
            ClientBuilder::new()
                .https_only(true)
                // A proxy would connect to addresses that nobody has checked.
                .no_proxy()
                .redirect(Policy::none())
                .referer(false)
                .dns_resolver(Arc::new(Resolver(reach)))
                .tls_certs_merge(roots.iter().cloned())
                .connect_timeout(CONNECT)
                .read_timeout(STALLED)
                .user_agent(concat!("roost/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|error| {
                    let reasons = reasons(&error);
                    unavailable(format!(
                        "this node cannot download over HTTPS: {reasons}; it needs root \
                         certificates, which most distributions have in the package ca-certificates"
                    ))
                })
        };
        Ok(Self {
            public: client(Reach::Public)?,
            anywhere: client(Reach::Anywhere)?,
        })
    }

    /// `hosts` may be anywhere, however far the caller gets.
    pub async fn download(
        &self,
        url: &str,
        reach: Reach,
        hosts: &BTreeSet<String>,
        into: &mut Staged,
    ) -> Result<(), Problem> {
        let mut response = self.open(url, reach, hosts).await?;
        if let Some(length) = response.content_length() {
            into.expect(length)?;
        }
        while let Some(bytes) = response.chunk().await.map_err(failed)? {
            into.write(&bytes).await?;
        }
        Ok(())
    }

    /// Follows redirects itself, because each one has to be as acceptable as the first URL.
    async fn open(
        &self,
        url: &str,
        reach: Reach,
        hosts: &BTreeSet<String>,
    ) -> Result<Response, Problem> {
        let mut url = check(url)?;
        for _ in 0..=MAX_REDIRECTS {
            let reach = if host(&url).is_some_and(|host| hosts.contains(host)) {
                Reach::Anywhere
            } else {
                reach
            };
            let client = match reach {
                Reach::Public => &self.public,
                Reach::Anywhere => &self.anywhere,
            };
            // The resolver never sees a host that is an address already.
            if let Some(address) = literal(&url) {
                let allowed = reach
                    .allows(address, &mut None)
                    .map_err(|error| internal(format!("the networks of this node: {error}")))?;
                if !allowed {
                    return Err(private());
                }
            }
            let response = client.get(url.clone()).send().await.map_err(failed)?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let next = response.headers().get(LOCATION);
            let next = next
                .filter(|_| status.is_redirection())
                .and_then(|next| next.to_str().ok())
                .and_then(|next| url.join(next).ok());
            let Some(next) = next else {
                return Err(unavailable(format!("the server answered {status}")));
            };
            url = check(next.as_str())?;
        }
        Err(unavailable("the server redirects too often"))
    }
}

/// Without encryption, anybody on the way could see what is downloaded.
pub fn check(url: &str) -> Result<Url, Problem> {
    let url = Url::parse(url).ok();
    url.filter(|url| url.scheme() == "https" && url.has_host())
        .ok_or_else(|| {
            Problem::new(
                ProblemCode::Unprocessable,
                "images are downloaded over https only",
            )
        })
}

fn host(url: &Url) -> Option<&str> {
    let host = url.host_str()?;
    let address = (host.strip_prefix('[')).and_then(|host| host.strip_suffix(']'));
    Some(address.unwrap_or(host))
}

fn literal(url: &Url) -> Option<IpAddr> {
    host(url)?.parse().ok()
}

fn private() -> Problem {
    let detail = "the image is not at a public address; only who may change the node's storage \
                  pools may download from its own networks, unless the settings of the node name the \
                  host in images.privateHosts";
    Problem::new(ProblemCode::Forbidden, detail)
}

fn unavailable(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Unavailable, detail)
}

fn failed(error: reqwest::Error) -> Problem {
    let mut source: Option<&dyn Error> = Some(&error);
    while let Some(error) = source {
        if error.is::<Private>() {
            return private();
        }
        source = error.source();
    }
    // A redirect may lead to a URL that works like a password.
    let error = error.without_url();
    unavailable(format!("the download failed: {}", reasons(&error)))
}

/// reqwest's own message leaves out what went wrong.
fn reasons(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        text.push_str(": ");
        text.push_str(&error.to_string());
        source = error.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_names_an_https_server() {
        check("https://example.net/x.qcow2").unwrap();
        for bad in [
            "http://example.net/x",
            "ftp://example.net/",
            "https://",
            "x",
        ] {
            assert_eq!(check(bad).unwrap_err().status, 422, "{bad}");
        }
        let address = |url: &str| literal(&check(url).unwrap()).map(|ip| ip.to_string());
        assert_eq!(address("https://[::1]/x").as_deref(), Some("::1"));
        // Other spellings of an address are normalized.
        assert_eq!(address("https://0x7f.1/x").as_deref(), Some("127.0.0.1"));
        assert_eq!(address("https://example.net/"), None);
        for (url, named) in [
            ("https://Images.LAN:8443/x", "images.lan"),
            // The Nix sandbox need not resolve a name with the final dot.
            ("https://localhost./x", "localhost."),
            ("https://[FD00::5]/x", "fd00::5"),
        ] {
            assert_eq!(host(&check(url).unwrap()), Some(named));
        }
    }

    #[test]
    fn private_addresses_are_refused_without_reading_routes() {
        let mut nearby = None;
        let address = "127.0.0.1".parse().unwrap();
        assert!(!Reach::Public.allows(address, &mut nearby).unwrap());
        assert!(Reach::Anywhere.allows(address, &mut nearby).unwrap());
        assert!(nearby.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_public_address_requires_route_discovery() {
        let address = "1.1.1.1".parse().unwrap();
        assert!(Reach::Public.allows(address, &mut None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_node_without_root_certificates_says_which_package_has_them() {
        // The environment of a test cannot change while others run, so it is that of a child.
        const FILE: &str = "SSL_CERT_FILE";
        const NOTHING: &str = "/dev/null";
        if std::env::var_os(FILE).is_some_and(|file| file == NOTHING) {
            let problem = Fetcher::new(&[]).map(drop).unwrap_err();
            assert_eq!(problem.code, ProblemCode::Unavailable);
            assert!(problem.detail.contains("ca-certificates"), "{problem}");
            return;
        }
        let name = "fetch::tests::a_node_without_root_certificates_says_which_package_has_them";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(FILE, NOTHING)
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
    }
}
