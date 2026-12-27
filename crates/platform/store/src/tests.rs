use std::{collections::BTreeMap, future::Future, path::Path};

use berth_api::{AuditRecord, EventAction, Kind, PeerKind, Problem, ProblemCode, Verdict};
use berth_types::{NodeId, ObjectId, UnixMillis};
use proptest::prelude::*;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{AuditClass, AuditPage, Expect, NewEvent, Record, Store, StoreError, Version};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pet {
    name: String,
    legs: u8,
}

impl Record for Pet {
    const KIND: &'static str = "pet";
    const SCHEMA: u16 = 2;

    fn key(&self) -> String {
        self.name.clone()
    }

    fn upgrade(from: u16, mut record: Value) -> Result<Value, StoreError> {
        assert_eq!(from, 1);
        record["legs"] = json!(4);
        Ok(record)
    }
}

fn pet(name: &str, legs: u8) -> Pet {
    Pet {
        name: name.into(),
        legs,
    }
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

fn event(id: u64) -> NewEvent {
    NewEvent {
        at: UnixMillis(id),
        kind: Kind::Vm,
        action: EventAction::Created,
        id: id.to_string(),
        name: None,
        project: None,
        message: String::new(),
    }
}

fn audit(at: u64) -> AuditRecord {
    AuditRecord {
        at: UnixMillis(at),
        node: NodeId::new([7; 16]),
        request_id: format!("request-{at}"),
        principal: None,
        op: "vm.list".into(),
        target: "node".into(),
        verdict: Verdict::Unauthenticated {
            reason: "no proof".into(),
        },
        peer: PeerKind::LocalSocket,
        proof: None,
        count: 1,
    }
}

/// Changes the file the way a person with `sqlite3` would.
fn edit(path: &Path, sql: &str) {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}

#[tokio::test]
async fn a_failed_write_leaves_nothing_behind() {
    let store = Store::in_memory().unwrap();
    let mut events = store.watch();
    let refused = store
        .write(|tx| {
            tx.put(&pet("rex", 4), Expect::Absent)?;
            tx.append_event(event(1))?;
            tx.append_audit(&audit(1))?;
            Err::<(), _>(Problem::new(ProblemCode::NoCapacity, "full").into())
        })
        .await
        .unwrap_err();
    assert_eq!(Problem::from(refused).code, ProblemCode::NoCapacity);
    let left = store
        .read(|tx| {
            Ok((
                tx.list::<Pet>()?,
                tx.events_since(0, 9)?,
                tx.audit_since(UnixMillis(0), 9)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(left, (vec![], vec![], vec![]));
    events.try_recv().unwrap_err();
}

#[tokio::test]
async fn a_panic_is_rolled_back_and_the_store_goes_on() {
    let store = Store::in_memory().unwrap();
    let result = store
        .write(|tx| -> Result<(), StoreError> {
            tx.put(&pet("rex", 4), Expect::Absent)?;
            panic!("a bug in a service");
        })
        .await;
    assert!(matches!(result, Err(StoreError::Closed)));
    store
        .write(|tx| tx.put(&pet("rex", 3), Expect::Absent))
        .await
        .unwrap();
}

#[tokio::test]
async fn watchers_hear_of_what_was_committed_in_order() {
    let store = Store::in_memory().unwrap();
    let mut events = store.watch();
    store
        .write(|tx| {
            tx.append_event(event(1))?;
            tx.append_event(event(2))
        })
        .await
        .unwrap();
    assert_eq!(events.recv().await.unwrap().seq, 1);
    let second = events.recv().await.unwrap();
    assert_eq!((second.seq, second.id.as_str()), (2, "2"));
    let since = store.read(|tx| tx.events_since(1, 10)).await.unwrap();
    assert_eq!(since, [second]);
}

#[tokio::test]
async fn old_events_are_dropped() {
    let store = Store::in_memory().unwrap();
    assert_eq!(store.read(|tx| tx.last_event()).await.unwrap(), 0);
    store
        .write(|tx| (0..10_005).try_for_each(|id| tx.append_event(event(id)).map(|_| ())))
        .await
        .unwrap();
    let first = store.read(|tx| tx.events_since(0, 1)).await.unwrap();
    assert_eq!(first[0].seq, 6);
    assert_eq!(store.read(|tx| tx.last_event()).await.unwrap(), 10_005);
    let next = store.write(|tx| tx.append_event(event(0))).await.unwrap();
    assert_eq!(next, 10_006);
}

#[tokio::test]
async fn only_one_process_opens_a_store_and_it_can_be_reopened() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("berth.db");
    let store = Store::open(&path).unwrap();
    assert!(matches!(Store::open(&path), Err(StoreError::InUse)));
    store
        .write(|tx| tx.put(&pet("rex", 4), Expect::Absent))
        .await
        .unwrap();
    let clone = store.clone();
    drop(store);
    assert!(matches!(Store::open(&path), Err(StoreError::InUse)));
    drop(clone);

    let store = Store::open(&path).unwrap();
    let rex = store.read(|tx| tx.get::<Pet>("rex")).await.unwrap();
    assert_eq!(rex.unwrap().record, pet("rex", 4));
    for entry in directory.path().read_dir().unwrap() {
        use std::os::unix::fs::PermissionsExt;
        let entry = entry.unwrap();
        let mode = entry.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{}", entry.path().display());
    }
}

#[tokio::test]
async fn old_records_are_upgraded_and_newer_ones_are_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("berth.db");
    drop(Store::open(&path).unwrap());
    edit(
        &path,
        "INSERT INTO record VALUES
            ('pet', 'new', 3, 2, '{\"name\":\"new\",\"wings\":2}'),
            ('pet', 'old', 1, 1, '{\"name\":\"old\"}');",
    );
    let store = Store::open(&path).unwrap();
    let old = store.read(|tx| tx.get::<Pet>("old")).await.unwrap();
    assert_eq!(old.unwrap().record, pet("old", 4));

    let refusals = [
        store
            .read(|tx| tx.get::<Pet>("new").map(|_| ()))
            .await
            .unwrap_err(),
        store
            .read(|tx| tx.list::<Pet>().map(|_| ()))
            .await
            .unwrap_err(),
        store
            .write(|tx| tx.put(&pet("new", 4), Expect::Any).map(|_| ()))
            .await
            .unwrap_err(),
        store
            .write(|tx| tx.delete::<Pet>("new", Expect::Any))
            .await
            .unwrap_err(),
    ];
    for refusal in refusals {
        assert!(matches!(refusal, StoreError::NewerSchema { .. }));
        assert!(Problem::from(refusal).detail.starts_with("newer_schema"));
    }
    drop(store);

    edit(&path, "PRAGMA user_version = 2;");
    assert!(matches!(
        Store::open(&path),
        Err(StoreError::NewerSchema { found: 2, .. })
    ));
}

#[tokio::test]
async fn an_unreadable_record_names_itself() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("berth.db");
    drop(Store::open(&path).unwrap());
    edit(
        &path,
        "INSERT INTO record VALUES ('pet', 'rex', 2, 1, '{\"name\":');",
    );
    let store = Store::open(&path).unwrap();
    let error = store.read(|tx| tx.get::<Pet>("rex")).await.unwrap_err();
    assert!(error.to_string().contains("pet rex"), "{error}");
}

#[test]
fn every_edit_of_the_audit_log_shows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("berth.db");
    for (edit_sql, broken_at) in [
        ("", None),
        (
            "UPDATE audit SET body = replace(body, 'vm.list', 'vm.show') WHERE seq = 3",
            Some(3),
        ),
        ("UPDATE audit SET at = 0 WHERE seq = 2", Some(2)),
        (
            "UPDATE audit SET digest = zeroblob(32) WHERE seq = 5",
            Some(5),
        ),
        ("DELETE FROM audit WHERE seq = 4", Some(5)),
        ("DELETE FROM audit WHERE seq = 1", Some(2)),
        ("DELETE FROM audit WHERE seq = 5", Some(5)),
        ("DELETE FROM audit", Some(5)),
        ("UPDATE audit SET class = 'allowed' WHERE seq = 5", Some(5)),
    ] {
        block_on(async {
            let store = Store::open(&path).unwrap();
            for at in 1..=5 {
                store
                    .write(move |tx| tx.append_audit(&audit(at)))
                    .await
                    .unwrap();
            }
            let since = store.read(|tx| tx.audit_since(UnixMillis(4), 9)).await;
            assert_eq!(since.unwrap(), [audit(4), audit(5)]);
        });
        edit(&path, edit_sql);
        let store = Store::open(&path).unwrap();
        let found = block_on(store.read(|tx| tx.verify_audit())).unwrap();
        assert_eq!(found, broken_at, "{edit_sql}");
        drop(store);
        std::fs::remove_file(&path).unwrap();
    }
}

fn allowed(at: u64) -> AuditRecord {
    let verdict = json!({ "allow": { "reason": "anyPrincipal" } });
    AuditRecord {
        verdict: serde_json::from_value(verdict).unwrap(),
        ..audit(at)
    }
}

fn denied(at: u64, peer: PeerKind) -> AuditRecord {
    AuditRecord {
        peer,
        verdict: Verdict::Refused {
            reason: "no".into(),
        },
        ..audit(at)
    }
}

#[tokio::test]
async fn a_page_never_splits_a_moment() {
    let store = Store::in_memory().unwrap();
    let log = [
        allowed(1),
        denied(2, PeerKind::Guest),
        allowed(2),
        allowed(2),
        denied(3, PeerKind::Fleet),
    ];
    for record in log.clone() {
        store
            .write(move |tx| tx.append_audit(&record))
            .await
            .unwrap();
    }
    let page = async |since: Option<u64>, limit, denied| {
        let page = AuditPage {
            since: since.map(UnixMillis),
            limit,
            denied,
        };
        store.read(move |tx| tx.audit_page(page)).await.unwrap()
    };
    assert_eq!(page(Some(0), 1, false).await, log[..1]);
    assert_eq!(page(Some(0), 2, false).await, log[..4]);
    assert_eq!(page(Some(3), 2, false).await, log[4..]);
    assert_eq!(page(None, 1, false).await, log[4..]);
    assert_eq!(page(None, 2, false).await, log[1..]);
    assert_eq!(page(None, 9, false).await, log);
    assert_eq!(page(None, 9, true).await, [log[1].clone(), log[4].clone()]);
}

#[test]
fn a_guest_is_one_on_every_channel() {
    let (vm, node) = ("01900000-0000-7000-8000-000000000000", NodeId::new([1; 16]));
    let root = json!({ "localAdmin": { "node": node, "uid": 0 } });
    let link = json!({ "vm": vm, "node": node, "grant": null, "privileges": [] });
    let guest = json!({ "workload": {
        "vm": vm,
        "incarnation": "01900000-0000-7000-8000-000000000001",
        "node": node,
        "project": { "name": "lab", "id": ObjectId::new([5; 16]) },
        "chain": { "root": root, "links": [link] },
    } });
    let passed_on = |record| AuditRecord {
        principal: serde_json::from_value(guest.clone()).unwrap(),
        ..record
    };
    for (record, class) in [
        (allowed(1), AuditClass::Allowed),
        (denied(1, PeerKind::Fleet), AuditClass::Refused),
        (denied(1, PeerKind::Guest), AuditClass::GuestRefused),
        (
            passed_on(denied(1, PeerKind::Fleet)),
            AuditClass::GuestRefused,
        ),
        (passed_on(allowed(1)), AuditClass::GuestAllowed),
    ] {
        assert_eq!(AuditClass::of(&record), class, "{record:?}");
    }
}

#[tokio::test]
async fn the_oldest_part_of_a_class_can_go() {
    let store = Store::in_memory().unwrap();
    let size = async |class| store.read(move |tx| tx.audit_size(class)).await.unwrap();
    let verified = async || store.read(|tx| tx.verify_audit()).await.unwrap();
    let append = async |at| {
        let write = store.write(move |tx| {
            tx.append_audit(&denied(at, PeerKind::Guest))?;
            tx.append_audit(&allowed(at))
        });
        write.await.unwrap()
    };
    let (guests, others) = (AuditClass::GuestRefused, AuditClass::Allowed);
    assert_eq!(size(guests).await, 0);
    for at in 1..=9 {
        assert_eq!(append(at).await, 2 * at);
    }
    let (full, untouched) = (size(guests).await, size(others).await);

    let trim = async |keep| {
        let write = store.write(move |tx| tx.trim_audit(guests, keep));
        write.await.unwrap();
        assert_eq!(verified().await, None);
        assert_eq!(size(others).await, untouched);
        size(guests).await
    };
    assert_eq!(trim(full).await, full);
    let half = trim(full / 2).await;
    assert!(half > full / 4 && half <= full / 2, "{half} of {full}");
    let since = store.read(|tx| tx.audit_since(UnixMillis(0), 99)).await;
    let kept = since.unwrap();
    assert_eq!(kept.iter().filter(|record| record.is_allowed()).count(), 9);
    assert_eq!(kept.last(), Some(&allowed(9)));
    assert!(!kept.contains(&denied(1, PeerKind::Guest)));

    assert_eq!(trim(0).await, 0);
    assert_eq!(append(10).await, 20);
    assert_eq!(verified().await, None);
    assert!(size(guests).await > 0);
}

#[derive(Clone, Debug)]
enum Step {
    Put(String, u8, Guess),
    Delete(String, Guess),
}

/// What the caller believes about the record.
#[derive(Clone, Copy, Debug)]
enum Guess {
    Any,
    Absent,
    Current,
    Outdated,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let guess = prop_oneof![
        Just(Guess::Any),
        Just(Guess::Absent),
        Just(Guess::Current),
        Just(Guess::Outdated)
    ];
    let step = prop_oneof![
        ("[abc]", any::<u8>(), guess.clone()).prop_map(|(key, legs, g)| Step::Put(key, legs, g)),
        ("[abc]", guess).prop_map(|(key, g)| Step::Delete(key, g)),
    ];
    prop::collection::vec(step, 1..40)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Against a map that remembers the version of each record.
    #[test]
    fn records_behave_like_a_map_with_versions(steps in steps()) {
        block_on(async {
            let store = Store::in_memory().unwrap();
            let mut model = BTreeMap::<String, (Version, u8)>::new();
            let mut newest = Version(0);
            for step in steps {
                let (key, guess) = match &step {
                    Step::Put(key, _, guess) | Step::Delete(key, guess) => (key.clone(), *guess),
                };
                let known = model.get(&key).copied();
                let expect = match (guess, known) {
                    (Guess::Any, _) => Expect::Any,
                    (Guess::Absent, _) => Expect::Absent,
                    (Guess::Current, Some((version, _))) => Expect::Version(version),
                    _ => Expect::Version(Version(u64::from(u32::MAX))),
                };
                let allowed = match expect {
                    Expect::Any => true,
                    Expect::Absent => known.is_none(),
                    Expect::Version(version) => known.is_some_and(|(v, _)| v == version),
                };
                match step {
                    Step::Put(key, legs, _) => {
                        let record = pet(&key, legs);
                        let result = store.write(move |tx| tx.put(&record, expect)).await;
                        assert_eq!(result.is_ok(), allowed);
                        if let Ok(version) = result {
                            assert!(version > newest);
                            newest = version;
                            model.insert(key, (version, legs));
                        }
                    }
                    Step::Delete(key, _) => {
                        let id = key.clone();
                        let result = store.write(move |tx| tx.delete::<Pet>(&id, expect)).await;
                        assert_eq!(result.is_ok(), allowed && known.is_some());
                        if result.is_ok() {
                            model.remove(&key);
                        }
                    }
                }
                let stored = store.read(|tx| tx.list::<Pet>()).await.unwrap();
                let stored: BTreeMap<_, _> = stored
                    .into_iter()
                    .map(|pet| (pet.record.name, (pet.version, pet.record.legs)))
                    .collect();
                assert_eq!(stored, model);
            }
        });
    }
}

#[tokio::test]
async fn an_unreadable_record_hides_no_other() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("db");
    let store = Store::open(&path).unwrap();
    let write = store.write(|tx| {
        tx.put(&pet("ann", 2), Expect::Absent)?;
        tx.put(&pet("rex", 4), Expect::Absent)
    });
    write.await.unwrap();
    edit(&path, "UPDATE record SET body = '{}' WHERE key = 'ann'");
    let read = store.read(|tx| tx.list_readable::<Pet>());
    let (pets, damaged) = read.await.unwrap();
    assert_eq!(pets.len(), 1);
    assert_eq!(pets[0].record, pet("rex", 4));
    assert!(damaged[0].to_string().contains("pet ann"), "{damaged:?}");
    store.read(|tx| tx.list::<Pet>()).await.unwrap_err();

    edit(&path, "UPDATE record SET schema = 3 WHERE key = 'ann'");
    let newer = store.read(|tx| tx.list_readable::<Pet>()).await;
    assert!(matches!(newer, Err(StoreError::NewerSchema { .. })));
}

#[tokio::test]
async fn an_optional_feature_interlocks_only_the_rows_that_need_it() {
    #[derive(Serialize, Deserialize)]
    struct VersionedPet(Pet);
    impl Record for VersionedPet {
        const KIND: &'static str = "pet";
        const SCHEMA: u16 = 3;
        fn key(&self) -> String {
            self.0.key()
        }
        fn write_schema(&self) -> u16 {
            if self.0.legs == 4 {
                Pet::SCHEMA
            } else {
                Self::SCHEMA
            }
        }
        fn upgrade(from: u16, record: Value) -> Result<Value, StoreError> {
            assert_eq!(from, Pet::SCHEMA);
            Ok(record)
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("db")).unwrap();
    store
        .write(|tx| {
            tx.put(&VersionedPet(pet("old", 4)), Expect::Absent)?;
            tx.put(&VersionedPet(pet("new", 2)), Expect::Absent)?;
            assert!(tx.get::<Pet>("old")?.is_some());
            assert_eq!(tx.list::<VersionedPet>()?.len(), 2);
            assert!(matches!(
                tx.get::<Pet>("new"),
                Err(StoreError::NewerSchema { .. })
            ));
            assert!(matches!(
                tx.put(&pet("new", 4), Expect::Any),
                Err(StoreError::NewerSchema { .. })
            ));
            tx.put(&VersionedPet(pet("new", 4)), Expect::Any)?;
            assert_eq!(tx.list::<Pet>()?.len(), 2);
            Ok(())
        })
        .await
        .unwrap();
}
