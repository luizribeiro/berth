//! A relay on 127.0.0.1.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use berth_api::{RelayLimits, RelayServerSpec, RelayTls};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

#[path = "../../berth-transport/tests/fleet/mod.rs"]
mod fleet;

use fleet::Fleet;

#[tokio::test(flavor = "multi_thread")]
async fn it_serves_tls_with_the_certificate_from_the_files() {
    let fleet = Fleet::new(1, [1; 32]);
    let directory = tempfile::tempdir().unwrap();
    let made = rcgen::generate_simple_self_signed(vec!["relay.example".to_owned()]).unwrap();
    let (cert, key) = (
        directory.path().join("cert.pem"),
        directory.path().join("key.pem"),
    );
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let spec = RelayServerSpec {
        bind: "127.0.0.1:0".parse().unwrap(),
        url: "https://relay.example".into(),
        tls: RelayTls::Files {
            cert: cert.to_str().unwrap().into(),
            key: key.to_str().unwrap().into(),
        },
        limits: RelayLimits::default(),
    };
    let relay = berth_relay::serve(&spec, fleet.admission(), None)
        .await
        .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(made.cert)).unwrap();
    let provider = iroh_relay::tls::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(relay.bound()).await.unwrap();
    let name = ServerName::try_from("relay.example").unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: relay.example\r\n\r\n")
        .await
        .unwrap();
    let mut reply = [0; 12];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"HTTP/1.1 200");
    relay.shutdown().await.unwrap();
}
