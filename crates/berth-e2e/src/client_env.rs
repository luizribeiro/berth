use std::{path::Path, process::Output};

use tempfile::TempDir;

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
    pub async fn berth(&self, _args: &[&str]) -> anyhow::Result<Output> {
        todo!()
    }
}
