#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::{
    io::{Seek as _, Write as _},
    process::{Command, Stdio},
};

#[test]
fn the_native_decoder_is_refused_before_it_reports() {
    let managed = "--sandbox-worker=1:5:data:67108864";
    for (option, stdout) in [
        (None, &b""[..]),
        (Some(managed), &b"BRW\x01\x01\0\0\0\0"[..]),
    ] {
        let mut raw = tempfile::tempfile().unwrap();
        raw.write_all(&[0; 512]).unwrap();
        raw.rewind().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_roostd"))
            .args(["inspect-image", "--format", "raw"])
            .args(option)
            .env_clear()
            .stdin(Stdio::from(raw))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(output.stdout, stdout, "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("cannot enforce the worker requirements"));
    }
}
