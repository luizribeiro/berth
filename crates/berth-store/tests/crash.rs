//! Kills a process that writes without pause, and checks that everything it was told is there.
#![allow(clippy::unwrap_used)]

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

use berth_api::{AuditRecord, EventAction, Kind, PeerKind, Verdict};
use berth_store::{Expect, NewEvent, Record, Store};
use berth_types::{NodeId, UnixMillis};
use serde::{Deserialize, Serialize};

const DATABASE: &str = "BERTH_TEST_CRASH_DATABASE";

#[derive(Serialize, Deserialize)]
struct Entry {
    number: u64,
    padding: String,
}

impl Record for Entry {
    const KIND: &'static str = "entry";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        format!("{:08}", self.number)
    }
}

/// Rewritten by every transaction.
#[derive(Serialize, Deserialize)]
struct Count {
    entries: u64,
}

impl Record for Count {
    const KIND: &'static str = "count";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        "only".into()
    }
}

async fn append(store: &Store) -> u64 {
    store
        .write(|tx| {
            let count = tx.get::<Count>("only")?;
            let number = count.map_or(0, |count| count.record.entries);
            let entry = Entry {
                number,
                padding: "x".repeat(3000),
            };
            tx.put(&entry, Expect::Absent)?;
            tx.append_event(NewEvent {
                at: UnixMillis(number),
                kind: Kind::Vm,
                action: EventAction::Created,
                id: number.to_string(),
                name: None,
                project: None,
                message: String::new(),
            })?;
            tx.append_audit(&AuditRecord {
                at: UnixMillis(number),
                node: NodeId::new([1; 16]),
                request_id: number.to_string(),
                principal: None,
                op: "vm.create".into(),
                target: "node".into(),
                verdict: Verdict::Unauthenticated {
                    reason: "test".into(),
                },
                peer: PeerKind::System,
                proof: None,
                count: 1,
            })?;
            let entries = number + 1;
            tx.put(&Count { entries }, Expect::Any)?;
            Ok(entries)
        })
        .await
        .unwrap()
}

/// Not a test of its own: the process that gets killed.
#[tokio::test]
async fn writer() {
    let Some(path) = std::env::var_os(DATABASE) else {
        return;
    };
    let store = Store::open(Path::new(&path)).unwrap();
    loop {
        let entries = append(&store).await;
        let mut stdout = std::io::stdout();
        writeln!(stdout, "wrote {entries}").unwrap();
        stdout.flush().unwrap();
    }
}

#[tokio::test]
async fn nothing_acknowledged_is_lost_to_a_kill() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("berth.db");
    let mut before = 0;
    for round in [1, 7, 20, 60] {
        let mut writer = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "writer", "--nocapture"])
            .env(DATABASE, &path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let acknowledged = |line: String| line.rsplit_once("wrote ")?.1.parse::<u64>().ok();
        let mut numbers = BufReader::new(writer.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .filter_map(acknowledged);
        let mut last = numbers.nth(round - 1).unwrap();
        writer.kill().unwrap();
        // Whatever it still managed to say counts too.
        last = numbers.last().unwrap_or(last);
        writer.wait().unwrap();
        assert!(last >= before + round as u64);

        let store = Store::open(&path).unwrap();
        let (entries, count, events, broken) = store
            .read(|tx| {
                Ok((
                    tx.list::<Entry>()?,
                    tx.get::<Count>("only")?.unwrap().record.entries,
                    tx.events_since(0, u32::MAX)?.len(),
                    tx.verify_audit()?,
                ))
            })
            .await
            .unwrap();
        // One more may have been committed without being acknowledged.
        assert!(count == last || count == last + 1, "{last}, then {count}");
        let numbers: Vec<_> = entries.iter().map(|entry| entry.record.number).collect();
        assert_eq!(numbers, (0..count).collect::<Vec<_>>());
        assert_eq!(events as u64, count);
        assert_eq!(broken, None);
        before = count;
    }
}
