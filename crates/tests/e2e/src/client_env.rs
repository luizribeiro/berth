use std::{
    path::Path,
    process::{Output, Stdio},
};

use roost_fleet_core::InviteToken;
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt as _, process::Command};

use crate::bin;

/// A machine that has only the CLI: its own home, no roostd and no hypervisor.
pub struct ClientEnv {
    home: TempDir,
}

impl ClientEnv {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            home: TempDir::with_prefix("roost-test-")?,
        })
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// Runs the CLI with this home and none of the caller's environment.
    pub async fn roost(&self, args: &[&str]) -> anyhow::Result<Output> {
        Ok(roost(command(self.home()), args, None).await?)
    }
}

/// Keep the developer's configuration out of every test, including interactive commands.
pub(crate) fn command(home: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(bin("roost"));
    command.env_clear().env("HOME", home);
    command
}

pub(crate) async fn roost(
    command: std::process::Command,
    args: &[&str],
    answer: Option<&str>,
) -> std::io::Result<Output> {
    let mut command = Command::from(command);
    command.kill_on_drop(true);
    match answer {
        Some(answer) => run_with(command, args, answer).await,
        None => run(command, args).await,
    }
}

/// Runs `roost` with these arguments. It takes an invite only on its standard input, so one among
/// them goes there.
pub async fn run(command: Command, args: &[&str]) -> std::io::Result<Output> {
    let is_invite = |arg: &&str| arg.starts_with(InviteToken::PREFIX);
    let invite = args.iter().copied().find(is_invite).unwrap_or_default();
    let args = args
        .iter()
        .map(|arg| if is_invite(arg) { "-" } else { *arg });
    run_with(command, &args.collect::<Vec<_>>(), invite).await
}

async fn run_with(mut command: Command, args: &[&str], input: &str) -> std::io::Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A program that ends early does not read it.
        let _ = stdin.write_all(input.as_bytes()).await;
    }
    child.wait_with_output().await
}
