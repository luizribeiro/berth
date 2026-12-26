//! The relay that runs on this node, and what it says about whoever it turned away.

use std::{
    fs::{DirBuilder, File},
    io::{self, Read, Seek, SeekFrom},
    net::SocketAddr,
    os::unix::fs::DirBuilderExt as _,
    path::Path,
    sync::{Arc, MutexGuard, PoisonError, Weak},
    time::Duration,
};

use berth_api::{AuditRecord, PeerKind, Problem, RelayServerSpec, Verdict};
use berth_privd_proto::{CoreRequest, HostMode};
use berth_store::Expect;
use berth_transport::{RelayConfig, refusals_log, write_relay_files};
use berth_types::UnixMillis;
use serde::Deserialize;
use tokio::{
    net::TcpStream,
    task::spawn_blocking,
    time::{sleep, timeout},
};

use crate::{
    FleetNode,
    errors::internal,
    records::{ONLY, RelayLogRecord},
    replica::Live,
};

const INTERVAL: Duration = Duration::from_secs(30);
const START_LIMIT: Duration = Duration::from_secs(5);
const START_PAUSE: Duration = Duration::from_millis(250);
/// The relay writes this file, and whoever is refused decides part of what is in it.
const MAX_READ: u64 = 64 << 10;
const MAX_TEXT: usize = 256;

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Refusal {
    at: UnixMillis,
    endpoint: String,
    reason: String,
    /// Refusals before this one that the relay did not write down.
    #[serde(default)]
    skipped: u32,
}

/// Printable text of a bounded length.
fn tame(text: &str) -> String {
    let printable = text.chars().filter(|c| !c.is_control());
    printable.take(MAX_TEXT).collect()
}

/// Whole lines after `offset`, and where to go on. The relay empties the file when it gets long.
fn read_refusals(path: &Path, offset: u64) -> io::Result<(Vec<Refusal>, u64)> {
    let mut file = File::open(path)?;
    let start = if file.metadata()?.len() < offset {
        0
    } else {
        offset
    };
    file.seek(SeekFrom::Start(start))?;
    let mut text = Vec::new();
    file.take(MAX_READ).read_to_end(&mut text)?;
    let end = match text.iter().rposition(|byte| *byte == b'\n') {
        Some(end) => end + 1,
        // Too long for a line that the relay writes.
        None if text.len() as u64 == MAX_READ => text.len(),
        None => 0,
    };
    let lines = text[..end].split(|byte| *byte == b'\n');
    let refusals = lines.filter_map(|line| serde_json::from_slice(line).ok());
    Ok((refusals.collect(), start + end as u64))
}

impl FleetNode {
    /// Why the relay that the settings ask for does not work.
    pub(crate) fn relay_problem(&self) -> MutexGuard<'_, Option<String>> {
        (self.relay_problem.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    async fn run_relay(&self, run: bool) -> Result<(), Problem> {
        let request = CoreRequest::Relay { run }.into();
        let done = self.deps.host.call(request).await;
        done.map(drop).map_err(|refusal| internal(refusal.message))
    }

    /// A relay believes in one fleet until it ends, and it may have outlived the berthd that
    /// started it.
    async fn relay_serves_another_fleet(&self, live: &Live) -> Result<bool, Problem> {
        let config = self.deps.host.paths().relay().join("config.toml");
        let told = spawn_blocking(move || RelayConfig::read(&config)).await;
        let told = told.map_err(|error| internal(error.to_string()))?;
        Ok(told.is_ok_and(|told| told.fleet != live.roster.fleet_id()))
    }

    async fn describe_to_relay(
        &self,
        live: Arc<Live>,
        server: RelayServerSpec,
    ) -> Result<(), Problem> {
        let directory = self.deps.host.paths().relay();
        let is_ours = self.deps.host.mode() == HostMode::User;
        let written = spawn_blocking(move || {
            // In system mode the directory belongs to two accounts, and tmpfiles.d makes it.
            if is_ours {
                let mut private = DirBuilder::new();
                let made = private.recursive(true).mode(0o700).create(&directory);
                made.map_err(|error| error.to_string())?;
            }
            write_relay_files(&directory, &server, &live.chain).map_err(|error| error.to_string())
        });
        let written = written.await.map_err(|error| internal(error.to_string()))?;
        written.map_err(|why| internal(format!("cannot describe the fleet to the relay: {why}")))
    }

    async fn audit_refusals(&self) -> Result<(), Problem> {
        let path = refusals_log(&self.deps.host.paths().relay());
        let read = self.deps.store.read(|tx| tx.get::<RelayLogRecord>(ONLY));
        let before = read.await?.map_or(0, |row| row.record.read);
        let offset = before;
        let read = spawn_blocking(move || read_refusals(&path, offset)).await;
        let read = read.map_err(|error| internal(error.to_string()))?;
        let (refusals, offset) = read.map_err(|error| internal(error.to_string()))?;
        let access = self.deps.late.access()?;
        for refusal in refusals {
            let record = AuditRecord {
                at: refusal.at,
                node: self.deps.node.id,
                request_id: String::new(),
                principal: None,
                op: "relay.connect".to_owned(),
                target: tame(&refusal.endpoint),
                verdict: Verdict::Refused {
                    reason: tame(&refusal.reason),
                },
                peer: PeerKind::Relay,
                proof: None,
                count: refusal.skipped.saturating_add(1),
            };
            access.audit(record).await?;
        }
        if offset != before {
            let record = RelayLogRecord { read: offset };
            (self.deps.store)
                .write(move |tx| tx.put(&record, Expect::Any))
                .await?;
        }
        Ok(())
    }
}

/// The host says that it starts the relay, and not how that ended.
async fn until_it_listens(address: SocketAddr) -> Result<(), Problem> {
    let mut tries = START_LIMIT.as_millis() / START_PAUSE.as_millis();
    while let Err(error) = TcpStream::connect(address).await {
        if tries == 0 {
            let why = format!("nothing listens on {address}: {error}. Its log says why");
            return Err(internal(why));
        }
        tries -= 1;
        sleep(START_PAUSE).await;
    }
    Ok(())
}

/// Keeps the relay as the settings of this node say, and tells it who is in the fleet.
pub async fn run(node: Weak<FleetNode>) {
    let Some((mut rosters, mut settings)) = node
        .upgrade()
        .map(|node| (node.replica.rosters(), node.replica.settings_changes()))
    else {
        return;
    };
    let mut running = None;
    loop {
        let Some(node) = node.upgrade() else { return };
        rosters.mark_unchanged();
        let relay = settings.borrow_and_update().relay.clone();
        let wanted = relay.is_some();
        let done = async {
            if let Some(server) = relay.clone() {
                let live = node.replica.now();
                // Before the new description, so that a crash in between cannot hide the need.
                if node.relay_serves_another_fleet(&live).await? {
                    node.run_relay(false).await?;
                    running = None;
                }
                node.describe_to_relay(live, server).await?;
            }
            if running != Some(wanted) {
                node.run_relay(wanted).await?;
            }
            running = Some(wanted);
            if let Some(server) = relay {
                node.audit_refusals().await?;
                until_it_listens(server.bind).await?;
            }
            Ok::<_, Problem>(())
        };
        let problem = done.await.err().map(|problem| problem.detail);
        match &problem {
            Some(detail) if wanted => tracing::warn!(%detail, "the relay is not as it should be"),
            Some(detail) => tracing::debug!(%detail, "cannot stop the relay"),
            None => {}
        }
        *node.relay_problem() = problem.filter(|_| wanted);
        drop(node);
        let change = async {
            tokio::select! {
                changed = rosters.changed() => changed,
                changed = settings.changed() => changed,
            }
        };
        if let Ok(Err(_)) = timeout(INTERVAL, change).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn refusals_are_read_once_and_in_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refusals.log");
        let line = |reason: &str| {
            format!("{{\"at\":1,\"endpoint\":\"e\",\"reason\":\"{reason}\",\"skipped\":2}}\n")
        };
        let reasons = |read: &(Vec<Refusal>, u64)| -> Vec<String> {
            read.0
                .iter()
                .map(|refusal| refusal.reason.clone())
                .collect()
        };
        let (first, second) = (line("first"), line("second"));
        fs::write(&path, format!("{first}not json\n{}", &second[..9])).unwrap();
        let read = read_refusals(&path, 0).unwrap();
        assert_eq!(reasons(&read), ["first"]);
        assert_eq!(read.0[0].skipped, 2);

        fs::write(&path, format!("{first}not json\n{second}")).unwrap();
        let read = read_refusals(&path, read.1).unwrap();
        assert_eq!(reasons(&read), ["second"]);
        assert_eq!(reasons(&read_refusals(&path, read.1).unwrap()), [""; 0]);

        // The relay started the file again.
        fs::write(&path, &second).unwrap();
        assert_eq!(reasons(&read_refusals(&path, read.1).unwrap()), ["second"]);

        // Nothing makes it stop for ever.
        fs::write(&path, vec![b'x'; MAX_READ as usize + 1]).unwrap();
        let read = read_refusals(&path, 0).unwrap();
        assert_eq!((read.0.len(), read.1), (0, MAX_READ));
    }

    #[test]
    fn the_text_of_strangers_is_bounded() {
        assert_eq!(tame("a\n\u{1b}[31mb"), "a[31mb");
        assert_eq!(tame(&"x".repeat(1000)).len(), MAX_TEXT);
    }
}
