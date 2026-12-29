//! One node behind a Unix socket. It checks nothing, because the client is what is tested.

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Output, Stdio},
    sync::{Arc, LazyLock, Mutex},
};

use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use roost_api::{Method, OPS, OpSpec, Problem, ProblemCode};
use roost_transport::{ApiStream, Listener, ServerLimits, UnixTransport, accept_upgrade, serve};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, process::Command};

/// The instance that every test uses. Its directories are the test's own.
const INSTANCE: &str = "roost-test";

#[derive(Clone, Debug)]
pub struct Seen {
    pub op: &'static OpSpec,
    pub path: String,
    /// Decoded, as pairs.
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Seen {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        let found = self.query.iter().find(|(key, _)| key == name);
        found.map(|(_, value)| value.as_str())
    }
}

type Talk = Box<dyn FnOnce(ApiStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub enum Answer {
    Reply(u16, Bytes),
    Image(Value, Bytes),
    /// Accepts the stream and talks on it.
    Stream(Talk),
    HangUp,
    NoReply,
}

pub fn ok(body: &impl Serialize) -> Answer {
    status(200, body)
}

pub fn status(status: u16, body: &impl Serialize) -> Answer {
    Answer::Reply(status, serde_json::to_vec(body).unwrap().into())
}

pub fn problem(code: ProblemCode) -> Answer {
    let problem = Problem::new(code, "because the test says so");
    status(problem.status, &problem)
}

pub fn stream<F>(talk: impl FnOnce(ApiStream) -> F + Send + 'static) -> Answer
where
    F: Future<Output = ()> + Send + 'static,
{
    Answer::Stream(Box::new(move |stream| Box::pin(talk(stream))))
}

type Script = Arc<dyn Fn(&Seen) -> Answer + Send + Sync>;

type Log = Arc<Mutex<Vec<Seen>>>;

pub struct Node {
    dir: TempDir,
    log: Log,
    /// What a node elsewhere hears, if the program here has a context for it.
    elsewhere: Option<Log>,
}

impl Node {
    pub fn start(script: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("roost-test-")
            .tempdir()
            .unwrap();
        let socket = dir.path().join("run/roost").join(INSTANCE).join("api.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixTransport::bind(&socket, 0o600).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let node = Self {
            dir,
            log,
            elsewhere: None,
        };
        node.serve(listener, script);
        node
    }

    /// Has the program here ask this other node too.
    pub fn away_from(mut self, other: &Self) -> Self {
        self.elsewhere = Some(other.log.clone());
        self
    }

    /// Answers what arrives here too.
    pub fn serve(
        &self,
        listener: impl Listener + 'static,
        script: impl Fn(&Seen) -> Answer + Send + Sync + 'static,
    ) {
        let (script, seen): (Script, _) = (Arc::new(script), self.log.clone());
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(script.clone(), seen.clone(), request));
            let never = std::future::pending();
            serve(&listener, service, ServerLimits::default(), never).await;
        });
    }

    /// The directory of the test, which is also the home directory of the program.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn write(&self, name: &str, text: &str) -> String {
        let path = self.path(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// Every request so far.
    pub fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }

    /// The last request for this operation.
    pub fn last(&self, op: &str) -> Seen {
        let seen = self.seen();
        let last = seen.iter().rfind(|seen| seen.op.id == op);
        last.unwrap_or_else(|| panic!("{op} was not called"))
            .clone()
    }

    /// The program, for this node and with directories of its own.
    pub fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut command = Command::from(isolated(self.dir.path()));
        command.env("ROOST_INSTANCE", INSTANCE).args(args);
        command.kill_on_drop(true);
        command
    }

    pub async fn roost(&self, args: &[&str]) -> Output {
        self.roost_with(args, b"").await
    }

    pub async fn roost_with(&self, args: &[&str], stdin: &[u8]) -> Output {
        let logs = || std::iter::once(&self.log).chain(&self.elsewhere);
        let before: Vec<_> = logs().map(|log| log.lock().unwrap().len()).collect();
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A program that ends early does not read it.
        let _ = child.stdin.take().unwrap().write_all(stdin).await;
        let output = child.wait_with_output().await.unwrap();
        for (log, before) in logs().zip(before) {
            let seen = log.lock().unwrap()[before..].to_vec();
            let undeclared = seen.iter().find(|seen| !may_ask(args, seen.op.id));
            let undeclared = undeclared.map(|seen| seen.op.id);
            assert_eq!(undeclared, None, "the binding of {args:?} lacks it");
        }
        output
    }

    pub async fn ok(&self, args: &[&str]) -> String {
        let output = self.roost(args).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        String::from_utf8(output.stdout).unwrap()
    }

    pub async fn json(&self, args: &[&str]) -> Value {
        let args = [&["--output", "json"], args].concat();
        let text = self.ok(&args).await;
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{args:?}: {error}: {text}"))
    }

    /// Returns what the program said about the failure.
    pub async fn fails(&self, args: &[&str], code: i32) -> String {
        let output = self.roost(args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        stderr
    }
}

/// What `commands.json` says about a command.
#[derive(Deserialize)]
pub struct Declared {
    pub path: String,
    #[serde(default)]
    operations: BTreeSet<String>,
    #[serde(default)]
    needs: BTreeSet<String>,
    #[serde(default)]
    waits: bool,
}

impl Declared {
    pub fn asks(&self) -> BTreeSet<&str> {
        let all = self.operations.iter().chain(&self.needs);
        all.map(String::as_str).collect()
    }
}

/// The command in these arguments, wherever it begins.
pub fn declared(args: &[&str]) -> Option<&'static Declared> {
    static COMMANDS: LazyLock<Vec<Declared>> = LazyLock::new(|| {
        let file: Value = serde_json::from_str(include_str!("../../commands.json")).unwrap();
        serde_json::from_value(file["commands"].clone()).unwrap()
    });
    let mut parts = (0..args.len()).flat_map(|start| {
        // The longest first, because `apply` has a command below it.
        let ends = (start + 1..=args.len()).rev();
        ends.map(move |end| args[start..end].join("."))
    });
    parts.find_map(|path| COMMANDS.iter().find(|command| command.path == path))
}

fn may_ask(args: &[&str], op: &str) -> bool {
    let command = declared(args);
    // The client library asks for these itself to find the node of a VM in a fleet.
    let finds = ["placement.plan", "roster.get", "vm.locate"].contains(&op);
    let finds = finds && args.contains(&"--context");
    let waits = op == "operation.get" && command.is_some_and(|command| command.waits);
    finds || waits || command.is_some_and(|command| command.asks().contains(op))
}

#[test]
fn a_command_is_matched_to_what_it_declares() {
    let path = |args| declared(args).map(|command| command.path.as_str());
    assert_eq!(
        path(&["-o", "json", "vm", "start", "web"]),
        Some("vm.start")
    );
    assert_eq!(path(&["apply", "diff", "all.json"]), Some("apply.diff"));
    assert_eq!(path(&["vm", "lst"]), None);

    let start = ["vm", "start", "web"];
    for op in ["vm.start", "vm.get", "operation.get"] {
        assert!(may_ask(&start, op), "{op}");
    }
    assert!(!may_ask(&start, "vm.stop"));
    assert!(!may_ask(&["vm", "show", "web"], "operation.get"));
    assert!(!may_ask(&start, "roster.get"));
    assert!(may_ask(
        &[&["--context", "home"], &start[..]].concat(),
        "roster.get"
    ));
}

/// The program without anything from the environment of whoever runs the tests.
pub fn isolated(dir: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_roost"));
    command
        .env_clear()
        .env("PATH", dir.join("bin"))
        .env("HOME", dir)
        .env("USER", "ana")
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir.join("run"));
    command
}

/// The operation that a request is for.
fn operation(method: &http::Method, path: &str) -> &'static OpSpec {
    let fits = |op: &&&OpSpec| {
        let (template, path) = (op.path.split('/'), path.split('/'));
        op.method.to_string() == method.as_str()
            && template.clone().count() == path.clone().count()
            && template
                .zip(path)
                .all(|(part, value)| part.starts_with('{') || part == value)
    };
    // A fixed part wins over a parameter.
    let candidates = OPS.iter().filter(fits);
    let best = candidates.min_by_key(|op| op.path.matches('{').count());
    best.unwrap_or_else(|| panic!("no operation is {method} {path}"))
}

async fn handle(
    script: Script,
    log: Arc<Mutex<Vec<Seen>>>,
    mut request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::io::Error> {
    let upgrade = accept_upgrade(&mut request).ok();
    let (head, body) = request.into_parts();
    let body = body.collect().await.map_err(std::io::Error::other)?;
    let query = head.uri.query().unwrap_or_default();
    let seen = Seen {
        op: operation(&head.method, head.uri.path()),
        path: head.uri.path().to_owned(),
        query: serde_urlencoded::from_str(query).unwrap(),
        headers: head.headers,
        body: body.to_bytes(),
    };
    log.lock().unwrap().push(seen.clone());
    match script(&seen) {
        Answer::NoReply => std::future::pending().await,
        Answer::HangUp => Err(std::io::Error::other("hung up")),
        Answer::Reply(status, body) => {
            let mut reply = Response::new(Full::new(body));
            *reply.status_mut() = status.try_into().unwrap();
            Ok(reply)
        }
        Answer::Image(facts, bytes) => {
            let mut reply = Response::new(Full::new(bytes));
            reply.headers_mut().insert(
                roost_api::IMAGE_FACTS_HEADER,
                facts.to_string().parse().unwrap(),
            );
            Ok(reply)
        }
        Answer::Stream(talk) => {
            let (reply, io) = upgrade.expect("the client asked for a stream");
            tokio::spawn(async move { talk(ApiStream::server(io.await.unwrap()).await).await });
            Ok(reply.map(|_| Full::default()))
        }
    }
}

#[test]
fn a_request_is_matched_to_its_operation() {
    let id = |method: Method, path: &str| {
        let method = http::Method::from_bytes(method.to_string().as_bytes()).unwrap();
        operation(&method, path).id
    };
    assert_eq!(id(Method::Get, "/v1/vms"), "vm.list");
    assert_eq!(id(Method::Get, "/v1/vms/web"), "vm.get");
    assert_eq!(id(Method::Get, "/v1/fleet/roster"), "roster.get");
    assert_eq!(id(Method::Post, "/v1/access/keys/x/revoke"), "key.revoke");
}
