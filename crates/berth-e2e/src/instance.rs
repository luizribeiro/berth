use std::path::{Path, PathBuf};

use berth_client::Client;
use berth_types::{InstanceName, VmId};
use tempfile::TempDir;

use crate::ClientEnv;

#[derive(Clone, Debug, Default)]
pub struct InstanceOptions {
    /// Run no guests.
    pub fake: bool,
    /// Accept other nodes and clients on a free port of 127.0.0.1.
    pub listen: bool,
    /// Also run a relay on 127.0.0.1.
    pub relay: bool,
    pub node_name: Option<String>,
}

/// One berthd with its own state, runtime directory, units and ports. Dropping it removes all of
/// them, also when the test panics.
pub struct Instance {
    name: InstanceName,
    state: TempDir,
    runtime: PathBuf,
}

impl Instance {
    /// Returns once the API answers.
    pub async fn start(_options: InstanceOptions) -> anyhow::Result<Self> {
        todo!()
    }

    /// Unique, and always begins with `berth-test-`.
    pub fn name(&self) -> &InstanceName {
        &self.name
    }

    pub fn state_dir(&self) -> &Path {
        self.state.path()
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    pub fn api_socket(&self) -> PathBuf {
        self.runtime.join("api.sock")
    }

    pub async fn client(&self) -> anyhow::Result<Client> {
        Ok(Client::local(&self.api_socket()).await?)
    }

    /// Runs the CLI against this instance.
    pub async fn berth(&self, _args: &[&str]) -> anyhow::Result<std::process::Output> {
        todo!()
    }

    pub fn daemon_pid(&self) -> anyhow::Result<u32> {
        todo!()
    }

    /// SIGKILL, as in a crash. VMs must not notice.
    pub async fn kill_daemon(&mut self) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn start_daemon(&mut self) -> anyhow::Result<()> {
        todo!()
    }

    /// The guest kernel's boot id. It changes if the guest restarted.
    pub async fn boot_id(&self, _vm: &VmId) -> anyhow::Result<String> {
        todo!()
    }

    pub async fn wait_console(&self, _vm: &VmId, _text: &str) -> anyhow::Result<()> {
        todo!()
    }

    /// A user on another machine, invited with this role.
    pub async fn invite_client(&self, _user: &str, _role: &str) -> anyhow::Result<ClientEnv> {
        todo!()
    }

    /// Units, processes, sockets and directories that still exist. Empty after a clean shutdown.
    pub fn leftovers(&self) -> anyhow::Result<Vec<String>> {
        todo!()
    }
}
