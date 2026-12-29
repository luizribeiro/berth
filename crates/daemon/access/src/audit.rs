//! What the log keeps, and when. Whatever changes something is on disk before it happens. A refusal
//! is not worth waiting for, because then whoever is refused a lot could keep everybody waiting.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use roost_api::{AuditQuery, AuditRecord, Method, OPS, PayloadKind, Problem, Verdict, ops};
use roost_service::Clock;
use roost_store::{AuditClass, AuditPage, Store, StoreError};
use roost_types::Millis;
use tokio::sync::Notify;

/// Identical refusals this close to each other are one record with a count.
const REFUSALS: Millis = Millis(10_000);
/// A page that reloads itself asks the same for hours.
const READS: Millis = Millis(60_000);

/// Different refusals of one caller within [`REFUSALS`]. Any more are counted without their target,
/// so nobody can fill the log by asking for something else each time.
const DIFFERENT: usize = 16;

/// Bytes of the log.
const CAPACITY: u64 = 256 << 20;

/// What a class may take of the log. A full one loses its own oldest records, so whoever is refused
/// a lot cannot push out who changed what, and guests push out only what guests did.
const fn share(class: AuditClass, capacity: u64) -> u64 {
    match class {
        AuditClass::Allowed => capacity / 2,
        AuditClass::Refused => capacity / 5 * 2,
        AuditClass::GuestAllowed | AuditClass::GuestRefused => capacity / 20,
    }
}

/// What two records have in common that need not both be kept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    principal: String,
    peer: String,
    verdict: String,
    op: String,
    target: String,
}

fn text(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

impl Key {
    fn of(record: &AuditRecord) -> Self {
        Self {
            principal: text(&record.principal),
            peer: text(&record.peer),
            verdict: text(&record.verdict),
            op: record.op.clone(),
            target: record.target.clone(),
        }
    }
}

struct Waiting {
    /// The first of them, with the number of those that are not on disk yet and the time of the
    /// last one.
    record: AuditRecord,
    until: Millis,
    /// Whether any of them is on disk.
    known: bool,
}

#[derive(Default)]
struct Pending {
    records: BTreeMap<Key, Waiting>,
    is_flushing: bool,
}

struct Inner {
    store: Store,
    clock: Arc<dyn Clock>,
    capacity: u64,
    pending: Mutex<Pending>,
    /// Held while records are neither in `pending` nor on disk, so that a list does not miss them.
    writing: tokio::sync::Mutex<()>,
    news: Notify,
}

#[derive(Clone)]
pub struct AuditLog(Arc<Inner>);

/// The calls that make room on a disk that is full, and those without which these would be refused:
/// most VMs are protected from being deleted, and some are locked.
const MAKE_ROOM: [&str; 8] = [
    ops::VM_STOP.spec.id,
    ops::VM_DELETE.spec.id,
    ops::VM_PATCH.spec.id,
    ops::VM_UNLOCK.spec.id,
    ops::SELF_DELETE.spec.id,
    ops::VOLUME_DELETE.spec.id,
    ops::IMAGE_DELETE.spec.id,
    ops::STORAGE_DELETE.spec.id,
];

/// Whether nothing may happen before the record is on disk.
fn must_wait(record: &AuditRecord) -> bool {
    let reads = OPS.iter().any(|op| {
        op.id == record.op && op.method == Method::Get && op.reply != PayloadKind::Upgrade
    });
    record.is_allowed() && !reads
}

impl AuditLog {
    pub fn new(store: Store, clock: Arc<dyn Clock>) -> Self {
        Self::with_capacity(store, clock, CAPACITY)
    }

    fn with_capacity(store: Store, clock: Arc<dyn Clock>, capacity: u64) -> Self {
        Self(Arc::new(Inner {
            store,
            clock,
            capacity,
            pending: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
            news: Notify::new(),
        }))
    }

    pub async fn add(&self, record: AuditRecord) -> Result<(), Problem> {
        if must_wait(&record) {
            return Ok(self.0.write(vec![record]).await?);
        }
        if self.0.remember(record) {
            let inner = self.0.clone();
            tokio::spawn(async move { inner.keep_flushing().await });
        }
        Ok(())
    }

    /// Writes what is only counted so far.
    pub async fn flush(&self) -> Result<(), Problem> {
        Ok(self.0.flush(true).await?)
    }

    /// Oldest first.
    pub async fn list(&self, query: &AuditQuery) -> Result<Vec<AuditRecord>, Problem> {
        self.flush().await?;
        let page = AuditPage {
            since: query.since,
            limit: query.page_size(),
            denied: query.denied,
        };
        Ok(self.0.store.read(move |tx| tx.audit_page(page)).await?)
    }
}

impl Inner {
    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether somebody has to start flushing.
    fn remember(&self, mut record: AuditRecord) -> bool {
        let now = self.clock.monotonic();
        let mut pending = self.pending();
        let mut key = Key::of(&record);
        if !record.is_allowed() && !pending.records.contains_key(&key) {
            let of_caller = pending.records.iter().filter(|(other, waiting)| {
                (&other.principal, &other.peer) == (&key.principal, &key.peer)
                    && !waiting.record.is_allowed()
            });
            if of_caller.count() >= DIFFERENT {
                record.target.clear();
                match &mut record.verdict {
                    Verdict::Refused { reason } | Verdict::Unauthenticated { reason } => {
                        "several reasons".clone_into(reason);
                    }
                    Verdict::Allow { .. } | Verdict::Deny { .. } | Verdict::Unknown => {}
                }
                key = Key::of(&record);
            }
        }
        let window = if record.is_allowed() { READS } else { REFUSALS };
        let mut is_new = false;
        pending
            .records
            .entry(key)
            .and_modify(|waiting| {
                waiting.record.count = waiting.record.count.saturating_add(record.count);
                // Whoever asks for the last minute wants to see it, whenever the first one was.
                waiting.record.at = waiting.record.at.max(record.at);
            })
            .or_insert_with(|| {
                is_new = true;
                Waiting {
                    record,
                    until: Millis(now.0.saturating_add(window.0)),
                    known: false,
                }
            });
        if is_new {
            self.news.notify_one();
        }
        !std::mem::replace(&mut pending.is_flushing, true)
    }

    async fn keep_flushing(&self) {
        const PAUSE: Duration = Duration::from_secs(1);
        loop {
            if let Err(error) = self.flush(false).await {
                tracing::error!(%error, "the audit log cannot be written, so refusals wait");
            }
            {
                let mut pending = self.pending();
                if pending.records.is_empty() {
                    pending.is_flushing = false;
                    return;
                }
            }
            tokio::select! {
                () = self.news.notified() => {}
                () = tokio::time::sleep(PAUSE) => {}
            }
        }
    }

    /// Writes what is new, and the repetitions of what is not as soon as no more are added to them.
    async fn flush(&self, all: bool) -> Result<(), StoreError> {
        let _writing = self.writing.lock().await;
        let now = self.clock.monotonic();
        let mut batch = Vec::new();
        self.pending().records.retain(|key, waiting| {
            let is_over = waiting.until <= now;
            if waiting.record.count > 0 && (all || is_over || !waiting.known) {
                batch.push((key.clone(), waiting.record.clone()));
                waiting.record.count = 0;
                waiting.known = true;
            }
            !is_over
        });
        if batch.is_empty() {
            return Ok(());
        }
        let records = batch.iter().map(|(_, record)| record.clone()).collect();
        let result = self.write(records).await;
        if result.is_err() {
            let mut pending = self.pending();
            for (key, record) in batch {
                let count = record.count;
                let waiting = pending.records.entry(key).or_insert(Waiting {
                    record: AuditRecord { count: 0, ..record },
                    until: now,
                    known: false,
                });
                waiting.record.count = waiting.record.count.saturating_add(count);
                waiting.known = false;
            }
        }
        result
    }

    async fn write(&self, records: Vec<AuditRecord>) -> Result<(), StoreError> {
        let capacity = self.capacity;
        let makes_room =
            |record: &AuditRecord| record.is_allowed() && MAKE_ROOM.contains(&record.op.as_str());
        let write = self.store.write(move |tx| {
            if records.iter().any(makes_room) {
                tx.use_reserve();
            }
            let mut classes = BTreeSet::new();
            for record in &records {
                tx.append_audit(record)?;
                classes.insert(AuditClass::of(record));
            }
            for class in classes {
                let share = share(class, capacity);
                if tx.audit_size(class)? > share {
                    // Some more, so that the next record does not have to make room again.
                    tx.trim_audit(class, share - share / 16)?;
                }
            }
            Ok(())
        });
        write.await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use roost_api::PeerKind;
    use roost_auth::{AllowReason, DenyCode, Principal};
    use roost_types::{NodeId, UnixMillis};

    use super::*;

    #[derive(Default)]
    struct TestClock(AtomicU64);

    impl Clock for TestClock {
        fn now(&self) -> UnixMillis {
            UnixMillis(1_000_000 + self.monotonic().0)
        }

        fn monotonic(&self) -> Millis {
            Millis(self.0.load(Ordering::Relaxed))
        }
    }

    const ME: NodeId = NodeId::new([1; 16]);

    fn record(op: &str, target: &str, verdict: Verdict) -> AuditRecord {
        AuditRecord {
            at: UnixMillis(1_000_000),
            node: ME,
            request_id: "1".to_owned(),
            principal: Some(Principal::LocalAdmin {
                node: ME,
                uid: 1,
                manifest: None,
            }),
            op: op.to_owned(),
            target: target.to_owned(),
            verdict,
            peer: PeerKind::LocalSocket,
            proof: None,
            count: 1,
        }
    }

    fn allow() -> Verdict {
        Verdict::Allow {
            reason: AllowReason::Owner,
        }
    }

    fn deny() -> Verdict {
        Verdict::Deny {
            code: DenyCode::NoRole,
        }
    }

    struct Setup {
        log: AuditLog,
        clock: Arc<TestClock>,
        store: Store,
    }

    fn setup(capacity: u64) -> Setup {
        let clock = Arc::new(TestClock::default());
        let store = Store::in_memory().unwrap();
        Setup {
            log: AuditLog::with_capacity(store.clone(), clock.clone(), capacity),
            clock,
            store,
        }
    }

    impl Setup {
        async fn stored(&self) -> Vec<AuditRecord> {
            let page = AuditPage {
                since: Some(UnixMillis(0)),
                limit: 100_000,
                denied: false,
            };
            (self.store.read(move |tx| tx.audit_page(page)).await).unwrap()
        }

        async fn list(&self, denied: bool) -> Vec<AuditRecord> {
            let query = AuditQuery {
                denied,
                ..AuditQuery::default()
            };
            self.log.list(&query).await.unwrap()
        }
    }

    #[tokio::test]
    async fn a_change_is_on_disk_when_it_is_allowed() {
        let setup = setup(CAPACITY);
        for op in ["vm.create", "vm.console", "an.op.of.a.later.release"] {
            setup.log.add(record(op, "/", allow())).await.unwrap();
        }
        assert_eq!(setup.stored().await.len(), 3);
        // Nothing waits for the record of a read.
        setup.log.add(record("vm.get", "/", allow())).await.unwrap();
        assert_eq!(setup.stored().await.len(), 3);
        assert_eq!(setup.list(false).await.len(), 4);
        assert_eq!(setup.list(true).await.len(), 0);
    }

    #[tokio::test]
    async fn what_makes_room_can_be_written_on_a_full_disk() {
        let Setup { log, store, .. } = setup(CAPACITY);
        store.fill_disk().await.unwrap();
        log.add(record("vm.stop", "/vms/web", allow()))
            .await
            .unwrap();
        // The reserve would soon be gone if everybody who only looks could use it.
        for op in ["vm.list", "vm.start"] {
            let _ = log.add(record(op, "/vms/web", allow())).await;
        }
        let _ = log.flush().await;
        let written = store.read(|tx| tx.audit_since(UnixMillis(0), 10)).await;
        let written: Vec<_> = written.unwrap().into_iter().map(|it| it.op).collect();
        assert_eq!(written, ["vm.stop"]);
    }

    #[tokio::test]
    async fn identical_refusals_are_one_record_with_a_count() {
        let setup = setup(CAPACITY);
        for _ in 0..500 {
            let refused = record("vm.stop", "/vms/a", deny());
            setup.log.add(refused).await.unwrap();
        }
        let other = record("vm.stop", "/vms/b", deny());
        setup.log.add(other).await.unwrap();
        let counts = |records: Vec<AuditRecord>| -> Vec<u32> {
            records.iter().map(|record| record.count).collect()
        };
        assert_eq!(counts(setup.list(true).await), [500, 1]);
        // The next ones are counted on their own, but written only after a while.
        for _ in 0..3 {
            let refused = record("vm.stop", "/vms/a", deny());
            setup.log.add(refused).await.unwrap();
        }
        setup.log.0.flush(false).await.unwrap();
        assert_eq!(counts(setup.stored().await), [500, 1]);
        setup.clock.0.store(REFUSALS.0, Ordering::Relaxed);
        setup.log.0.flush(false).await.unwrap();
        assert_eq!(counts(setup.stored().await), [500, 1, 3]);
        assert!(setup.log.0.pending().records.is_empty());
    }

    #[tokio::test]
    async fn a_list_has_the_refusals_that_are_being_written() {
        let directory = tempfile::tempdir().unwrap();
        // One in memory reads and writes in turns.
        let store = Store::open(&directory.path().join("store")).unwrap();
        let clock = Arc::new(TestClock::default());
        let log = AuditLog::with_capacity(store.clone(), clock, CAPACITY);
        log.0.remember(record("vm.stop", "/vms/a", deny()));

        let (go_on, waits) = std::sync::mpsc::channel();
        let query = AuditQuery::default();
        let (blocker, flushed, listed, ()) = tokio::join!(
            biased;
            store.write(move |_| {
                waits.recv().unwrap();
                Ok(())
            }),
            log.0.flush(false),
            log.list(&query),
            async {
                // Runs after what the list has read, if that does not wait for the write.
                store.read(|_| Ok(())).await.unwrap();
                log.add(record("vm.stop", "/vms/b", deny())).await.unwrap();
                go_on.send(()).unwrap();
            },
        );
        blocker.unwrap();
        flushed.unwrap();
        let targets: Vec<_> = listed.unwrap().into_iter().map(|it| it.target).collect();
        assert!(targets.contains(&"/vms/a".to_owned()), "{targets:?}");
    }

    #[tokio::test]
    async fn a_repeated_read_is_found_by_the_time_of_the_last_one() {
        let setup = setup(CAPACITY);
        let mut read = record("vm.get", "/vms/a", allow());
        for at in [1_000_000, 1_020_000, 1_058_000] {
            read.at = UnixMillis(at);
            setup.log.add(read.clone()).await.unwrap();
        }
        let query = AuditQuery {
            since: Some(UnixMillis(1_040_000)),
            ..AuditQuery::default()
        };
        let found = setup.log.list(&query).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].at, found[0].count), (read.at, 3));
    }

    #[tokio::test]
    async fn a_guessing_caller_gets_a_few_records_and_a_count() {
        let setup = setup(CAPACITY);
        for guess in 0..1000 {
            let refused = record("vm.get", &format!("/vms/{guess}"), deny());
            setup.log.add(refused).await.unwrap();
        }
        let mut other = record("vm.get", "/vms/1", deny());
        other.principal = None;
        setup.log.add(other).await.unwrap();
        let records = setup.list(true).await;
        assert_eq!(records.len(), DIFFERENT + 2);
        let total: u32 = records.iter().map(|record| record.count).sum();
        assert_eq!(total, 1001);
    }

    #[tokio::test]
    async fn each_class_loses_only_its_own_oldest_records() {
        const CAPACITY: u64 = 200_000;
        let setup = setup(CAPACITY);
        let size = async |class| {
            let size = setup.store.read(move |tx| tx.audit_size(class));
            size.await.unwrap()
        };
        let by = |peer, op: &str, n: u64, verdict| {
            let mut record = record(op, &format!("/vms/{n}"), verdict);
            record.peer = peer;
            record.at = UnixMillis(1_000_000 + n);
            record
        };
        let add = async |record| {
            setup.log.add(record).await.unwrap();
            setup.log.flush().await.unwrap();
        };
        add(by(PeerKind::LocalSocket, "vm.create", 0, allow())).await;
        add(by(PeerKind::Guest, "vm.exec", 0, allow())).await;
        for (peer, verdict, class) in [
            (PeerKind::Guest, deny as fn() -> _, AuditClass::GuestRefused),
            (PeerKind::Fleet, deny, AuditClass::Refused),
            (PeerKind::Guest, allow, AuditClass::GuestAllowed),
            (PeerKind::LocalSocket, allow, AuditClass::Allowed),
        ] {
            let kept = setup.stored().await;
            for n in 1..1500 {
                setup.clock.0.fetch_add(REFUSALS.0, Ordering::Relaxed);
                add(by(peer, "vm.start", n, verdict())).await;
            }
            let (size, share) = (size(class).await, share(class, CAPACITY));
            assert!((share / 10 * 9..=share).contains(&size), "{class:?} {size}");
            let now = setup.stored().await;
            // The newest is there, and nothing of any other class is gone.
            assert!(
                now.iter().any(|record| {
                    AuditClass::of(record) == class && record.target == "/vms/1499"
                })
            );
            for record in kept.iter().filter(|kept| AuditClass::of(kept) != class) {
                assert!(now.contains(record), "{class:?} took {record:?}");
            }
        }
        let broken = setup.store.read(|tx| tx.verify_audit()).await.unwrap();
        assert_eq!(broken, None);
    }

    #[tokio::test]
    async fn what_is_only_counted_can_be_written_at_once() {
        let setup = setup(CAPACITY);
        for _ in 0..5 {
            let refused = record("vm.stop", "/vms/a", deny());
            setup.log.add(refused).await.unwrap();
        }
        setup.log.flush().await.unwrap();
        let stored = setup.stored().await;
        assert_eq!(stored.iter().map(|record| record.count).sum::<u32>(), 5);
    }

    #[tokio::test]
    async fn the_first_refusal_is_written_without_being_asked_for() {
        let setup = setup(CAPACITY);
        let refused = record("vm.stop", "/vms/a", deny());
        setup.log.add(refused).await.unwrap();
        for _ in 0..500 {
            if !setup.stored().await.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the refusal is only in memory");
    }
}
