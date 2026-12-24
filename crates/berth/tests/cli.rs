use std::{
    ffi::OsStr,
    process::{Command, Output},
};

fn berth<S: AsRef<OsStr>>(args: &[S]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_berth"))
        .args(args)
        .output()
        .expect("failed to run berth")
}

fn assert_usage_error(output: &Output, context: &str) {
    assert_eq!(output.status.code(), Some(2), "{context}");
    assert!(output.stdout.is_empty(), "{context}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("usage: berth"), "{context}: {stderr}");
    assert_eq!(stderr.lines().count(), 1, "{context}");
}

#[test]
fn version_flags_print_version_and_exit_zero() {
    let expected = format!("berth {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let output = berth(&[flag]);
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
fn unknown_invocations_print_usage_and_exit_two() {
    for args in [&[][..], &["--help"], &["frobnicate"], &["-V", "extra"]] {
        assert_usage_error(&berth(args), &format!("args {args:?}"));
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_prints_usage_and_exits_two() {
    use std::os::unix::ffi::OsStrExt;

    let output = berth(&[OsStr::from_bytes(b"-V\xff")]);
    assert_usage_error(&output, "non-UTF-8 argument");
}
