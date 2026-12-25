//! One node behind a Unix socket. It checks nothing, because the client is what is tested.

use std::path::Path;

use berth_api::{Method, OPS, OpSpec};

/// The program without anything from the environment of whoever runs the tests.
pub fn isolated(dir: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_berth"));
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
