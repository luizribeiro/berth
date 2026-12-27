//! A small HTTPS server with a certificate that only the tests trust.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use reqwest::Certificate;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::CryptoProvider,
        pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
    },
};

use crate::{fetch::install_provider, service::lock};

#[derive(Clone)]
enum Answer {
    Content(Vec<u8>),
    /// Never sends the second half.
    Half(Vec<u8>),
    Redirect(String),
    /// Promises this many bytes and sends none.
    Announce(u64),
}

#[derive(Default)]
struct Site {
    answers: Mutex<BTreeMap<String, Answer>>,
    requests: AtomicUsize,
}

pub struct Server {
    address: SocketAddr,
    /// What a service trusts besides the certificates of the machine.
    pub roots: Vec<Certificate>,
    pub pem: String,
    site: Arc<Site>,
}

impl Server {
    pub async fn start() -> Self {
        install_provider();
        let names = ["127.0.0.1".to_owned(), "localhost".to_owned()];
        let signed = rcgen::generate_simple_self_signed(names).unwrap();
        let certificate = signed.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
        let provider = CryptoProvider::get_default().unwrap().clone();
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], PrivateKeyDer::Pkcs8(key))
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let site = Arc::new(Site::default());
        let served = Arc::clone(&site);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(acceptor.clone(), stream, Arc::clone(&served)));
            }
        });
        Self {
            address,
            roots: vec![Certificate::from_der(&certificate).unwrap()],
            pem: signed.cert.pem(),
            site,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://{}/{path}", self.address)
    }

    /// How many requests found something.
    pub fn requests(&self) -> usize {
        self.site.requests.load(Ordering::Relaxed)
    }

    fn add(&self, path: &str, answer: Answer) -> String {
        lock(&self.site.answers).insert(format!("/{path}"), answer);
        self.url(path)
    }

    pub fn serve(&self, path: &str, content: &[u8]) -> String {
        self.add(path, Answer::Content(content.to_vec()))
    }

    pub fn serve_half(&self, path: &str, content: &[u8]) -> String {
        self.add(path, Answer::Half(content.to_vec()))
    }

    pub fn redirect(&self, path: &str, to: &str) -> String {
        self.add(path, Answer::Redirect(to.to_owned()))
    }

    pub fn announce(&self, path: &str, size: u64) -> String {
        self.add(path, Answer::Announce(size))
    }
}

async fn answer(acceptor: TlsAcceptor, stream: TcpStream, site: Arc<Site>) {
    let Ok(stream) = acceptor.accept(stream).await else {
        return;
    };
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        if stream.read_line(&mut request).await.unwrap_or(0) == 0 {
            return;
        }
    }
    let path = request.split(' ').nth(1).unwrap_or_default();
    let answer = lock(&site.answers).get(path).cloned();
    if answer.is_some() {
        site.requests.fetch_add(1, Ordering::Relaxed);
    }
    let ok = |length: u64| format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
    let (head, body, hangs) = match answer {
        Some(Answer::Content(content)) => (ok(content.len() as u64), content, false),
        Some(Answer::Half(content)) => {
            let half = content[..content.len() / 2].to_vec();
            (ok(content.len() as u64), half, true)
        }
        Some(Answer::Announce(length)) => (ok(length), Vec::new(), true),
        Some(Answer::Redirect(to)) => {
            let head = format!("HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\n\r\n");
            (head, Vec::new(), false)
        }
        None => {
            let head = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
            (head.to_owned(), Vec::new(), false)
        }
    };
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.flush().await;
    if hangs {
        std::future::pending::<()>().await;
    }
    let _ = stream.shutdown().await;
}
