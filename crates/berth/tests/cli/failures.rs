//! Exit codes, which scripts rely on.

use crate::server::isolated;

/// Runs the program where there is no node.
fn alone(args: &[&str]) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    let output = isolated(dir.path()).args(args).output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    (output.status.code(), stderr)
}

#[test]
fn its_own_version_is_known_without_a_node() {
    let (code, error) = alone(&["--instance", "nobody", "version"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(error.contains("cannot reach the node"), "{error}");
    assert_eq!(alone(&["completions", "zsh"]).0, Some(0));
}
