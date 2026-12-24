use std::{path::Path, process::Output};

use tempfile::TempDir;
use tokio::process::Command;

use crate::bin;

/// A machine that has only the CLI: its own home, no berthd and no hypervisor.
pub struct ClientEnv {
    home: TempDir,
}

impl ClientEnv {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            home: TempDir::with_prefix("berth-test-")?,
        })
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// Runs the CLI with this home and none of the caller's environment.
    pub async fn berth(&self, args: &[&str]) -> anyhow::Result<Output> {
        Ok(berth(self.home(), &[], args).await?)
    }
}

/// Runs the CLI with an environment of its own, so nothing of the developer's gets into a test.
pub(crate) async fn berth(
    home: &Path,
    env: &[(&str, &std::ffi::OsStr)],
    args: &[&str],
) -> std::io::Result<Output> {
    Command::new(bin("berth"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .envs(env.iter().copied())
        .kill_on_drop(true)
        .output()
        .await
}
