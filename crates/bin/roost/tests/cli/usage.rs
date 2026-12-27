use std::{
    ffi::OsStr,
    process::{Command, Output},
};

fn roost<S: AsRef<OsStr>>(args: &[S]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_roost"))
        .args(args)
        .output()
        .expect("failed to run roost")
}

fn assert_usage_error(output: &Output, context: &str) {
    assert_eq!(output.status.code(), Some(2), "{context}");
    assert!(output.stdout.is_empty(), "{context}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Usage: roost"), "{context}: {stderr}");
}

#[test]
fn version_flags_print_version_and_exit_zero() {
    let expected = format!("roost {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let output = roost(&[flag]);
        assert_eq!(output.status.code(), Some(0), "flag {flag}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "flag {flag}"
        );
        assert!(output.stderr.is_empty(), "flag {flag}");
    }
}

#[test]
fn bash_completions_register_roost() {
    let output = roost(&["completions", "bash"]);
    assert!(output.status.success(), "{output:?}");
    let script = String::from_utf8(output.stdout).unwrap();
    assert!(
        script
            .lines()
            .any(|line| line.trim_start().starts_with("complete -F _roost ")
                && line.ends_with(" roost")),
        "missing completion registration for roost"
    );
}

#[test]
fn unknown_invocations_print_usage_and_exit_two() {
    for args in [&[][..], &["frobnicate"], &["vm"], &["vm", "show"]] {
        assert_usage_error(&roost(args), &format!("args {args:?}"));
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_prints_usage_and_exits_two() {
    use std::os::unix::ffi::OsStrExt;

    let output = roost(&[OsStr::from_bytes(b"vm\xff")]);
    assert_usage_error(&output, "non-UTF-8 argument");
}
