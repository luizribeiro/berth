//! What guests say, for tests that boot real ones.

use std::time::Duration;

use anyhow::{bail, ensure};
use berth_api::{
    AgentState, ConsoleQuery, ExecQuery, NoBody, ProjectQuery, StreamChannel, VmPath, ops,
};
use berth_client::{ApiStream, Client};
use berth_types::{ExecRequest, VmId, VmRef};
use tokio::time::{Instant, sleep, timeout_at};

use crate::Instance;

/// For a cloud image that boots while the machine is busy.
const BOOT: Duration = Duration::from_secs(180);

/// What a guest without an agent writes before the id to its console at every boot.
pub const BOOT_ID: &str = "berth-test-boot-id=";

fn path(vm: &VmId) -> VmPath {
    VmPath { vm: VmRef::Id(*vm) }
}

async fn console(client: &Client, vm: &VmId) -> anyhow::Result<ApiStream> {
    let query = ConsoleQuery {
        replay_bytes: Some(1 << 20),
        ..ConsoleQuery::default()
    };
    Ok(client.stream(&ops::VM_CONSOLE, path(vm), query).await?)
}

/// Reads what the console says until `found` finds something in it.
async fn read_console<T>(
    client: &Client,
    vm: &VmId,
    patience: Duration,
    found: impl Fn(&str) -> Option<T>,
) -> anyhow::Result<T> {
    let deadline = Instant::now() + patience;
    let mut stream = console(client, vm).await?;
    let mut said = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&said);
        if let Some(found) = found(&text) {
            return Ok(found);
        }
        let Ok(frame) = timeout_at(deadline, stream.recv()).await else {
            bail!("the console says only\n{text}");
        };
        let Some((_, data)) = frame? else {
            bail!("the console closed after\n{text}");
        };
        said.extend_from_slice(&data);
    }
}

fn last_boot_id(console: &str) -> Option<String> {
    let (_, after) = console.rsplit_once(BOOT_ID)?;
    // The line may still be on its way.
    let (id, _) = after.split_once(['\r', '\n'])?;
    Some(id.trim().to_owned())
}

async fn run(client: &Client, vm: &VmId, argv: &[&str]) -> anyhow::Result<String> {
    let request = ExecRequest {
        argv: argv.iter().map(ToString::to_string).collect(),
        env: Default::default(),
        cwd: None,
        user: None,
        pty: None,
    };
    let query = ExecQuery {
        project: None,
        request: serde_json::to_string(&request)?,
    };
    let mut stream = client.stream(&ops::VM_EXEC, path(vm), query).await?;
    let mut said = Vec::new();
    while let Some((channel, data)) = stream.recv().await? {
        if channel == StreamChannel::Stdout {
            said.extend_from_slice(&data);
        }
    }
    Ok(String::from_utf8(said)?)
}

impl Instance {
    /// Waits until the console has said this since the VM started.
    pub async fn wait_console(&self, vm: &VmId, text: &str) -> anyhow::Result<()> {
        let client = self.client().await?;
        read_console(&client, vm, BOOT, |said| said.contains(text).then_some(())).await
    }

    /// The guest kernel's boot id. It changes if the guest restarted. A guest without an agent has
    /// to write it to its console after [`BOOT_ID`].
    pub async fn boot_id(&self, vm: &VmId) -> anyhow::Result<String> {
        let client = self.client().await?;
        let deadline = Instant::now() + BOOT;
        loop {
            let shown = client.call(&ops::VM_GET, path(vm), ProjectQuery::default(), NoBody);
            if shown.await?.status.agent.state == AgentState::Ready {
                let file = "/proc/sys/kernel/random/boot_id";
                let id = run(&client, vm, &["/bin/sh", "-c", &format!("cat {file}")]).await?;
                return Ok(id.trim().to_owned());
            }
            let replayed = Duration::from_secs(2);
            if let Ok(id) = read_console(&client, vm, replayed, last_boot_id).await {
                return Ok(id);
            }
            ensure!(
                Instant::now() < deadline,
                "the guest has no agent and does not write {BOOT_ID}"
            );
            sleep(Duration::from_millis(200)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_of_the_last_boot_counts() {
        let said = format!("{BOOT_ID}one\r\nlogin: \r\n{BOOT_ID}two\r\n");
        assert_eq!(last_boot_id(&said).unwrap(), "two");
        assert_eq!(last_boot_id(&format!("{BOOT_ID}tw")), None);
        assert_eq!(last_boot_id("login:"), None);
    }
}
