use std::{io, process::Stdio};

use roost_hostfx::Programs;
use tokio::{io::AsyncWriteExt, process::Command};
use zeroize::Zeroizing;

const PROGRAM: &str = "roost-archive";

pub async fn run(args: &[&str], input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    let programs = Programs::beside_current().map_err(io::Error::other)?;
    let mut child = Command::new(programs.path(PROGRAM))
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    // It may not read any of it. Then its message says more than the closed pipe.
    let written = stdin.write_all(input).await;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(reason.trim().to_owned()));
    }
    written?;
    Ok(Zeroizing::new(output.stdout))
}
