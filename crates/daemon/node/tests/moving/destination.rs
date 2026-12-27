use std::{path::Path, sync::Arc};

use berth_auth::{Creator, OwnerChain, PolicyKind, Signer, SystemAuthority};
use berth_host::FakeEffects;
use berth_hostfx::Paths;
use berth_privd_proto::HostMode;
use berth_service::{
    Backend, Clock, Deps, FleetService, Late, NodeConfig, NodeIdentity, SomeServices, VmService,
    testing::{TestFleet, key},
};
use berth_store::Store;
use berth_types::{Epoch, Millis, NodeId, VmId};

use super::*;

const NOW: UnixMillis = UnixMillis(2_000_000);

struct SameGenesis;

impl Clock for SameGenesis {
    fn now(&self) -> UnixMillis {
        NOW
    }
    fn monotonic(&self) -> Millis {
        Millis(1)
    }
}

fn identity(n: u8, name: &str) -> NodeIdentity {
    NodeIdentity {
        id: NodeId::from_digest(&key(n).public().digest()),
        name: name.parse().unwrap(),
        signer: Arc::new(key(n)),
        transport_key: [n; 32],
    }
}

struct Site {
    host: Arc<FakeEffects>,
    roster: Arc<Roster>,
    vms: Arc<dyn VmService>,
    store: Store,
}

async fn boot(dir: &Path) -> Site {
    with_source(dir, berth_types::Arch::X86_64).await
}

async fn with_source(dir: &Path, arch: berth_types::Arch) -> Site {
    let home = dir.to_str().unwrap().to_owned();
    let env = ["HOME", "XDG_RUNTIME_DIR"].map(|key| (key.to_owned(), home.clone()));
    let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
    let host = Arc::new(FakeEffects::new(paths).unwrap());
    let store = Store::open(&dir.join("incoming.db")).unwrap();
    let deps = Deps {
        store: store.clone(),
        host: host.clone(),
        clock: Arc::new(SameGenesis),
        node: identity(1, "home"),
        config: Arc::new(NodeConfig::default()),
        late: Late::default(),
        backends: vec![Backend::Fake],
    };
    let fleet = TestFleet::new(&deps);
    fleet.add_node_with_arch("away", 2, arch);
    fleet.add_node("third", 3);
    let roster = fleet.roster();
    deps.late.fill_some(SomeServices {
        fleet: Some(fleet),
        ..SomeServices::default()
    });
    let services = crate::new(deps, SystemAuthority::for_wiring())
        .await
        .unwrap();
    Site {
        host,
        roster,
        vms: services.vms,
        store,
    }
}

impl Site {
    fn destination(&self) -> &dyn Destination {
        self.vms.destination().unwrap()
    }

    fn plan(&self) -> (Move, VmRow) {
        let forms = include_str!(concat!(
            "../forms/rows-",
            env!("CARGO_PKG_VERSION"),
            ".json"
        ));
        let rows: Vec<Value> = serde_json::from_str(forms).unwrap();
        let row = rows.iter().find(|row| row["title"] == "vm 5").unwrap();
        let mut row: VmRow = serde_json::from_value(row["value"].clone()).unwrap();
        let from = identity(2, "away");
        let project = self
            .roster
            .policy()
            .unique(PolicyKind::Project, &row.project.name)
            .unwrap();
        let root = Creator::LocalAdmin {
            node: from.id,
            uid: 0,
        };
        let source = VmRecord {
            fleet: self.roster.fleet_id(),
            vm: row.id,
            node: from.id,
            epoch: Epoch(1),
            name: row.name.clone(),
            project,
            chain: OwnerChain::new(root, row.id, from.id),
            spec_hash: recorded_hash(&row.digest_key, row.spec()),
            reservation: ReservationId::new(NOW, [1; 10]),
            at: NOW,
            hand_overs: Vec::new(),
        };
        row.signed = Signed::sign(&source, &key(2)).unwrap();
        let plan = Move {
            operation: OperationId::new(NOW, [1; 10]),
            vm: row.id,
            from: from.id,
            to: self.roster.home(),
            source: row.signed.clone(),
        };
        (plan, row)
    }
}

async fn depart<R: Send + 'static>(
    store: &Store,
    site: &Site,
    apply: impl FnOnce(Moves<'_>, &mut Tx<'_>) -> Result<R, StoreError> + Send + 'static,
) -> R {
    let node = identity(2, "away");
    let roster = site.roster.clone();
    store
        .write(move |tx| {
            apply(
                Moves {
                    node: &node,
                    roster: &roster,
                },
                tx,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_staged_vm_survives_restarts_and_only_the_exact_handoff_publishes_it() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = boot(dir.path()).await;
    let (plan, row) = site.plan();
    let (vm, op) = (plan.vm, plan.operation);
    let project = plan.source.peek_unverified().unwrap().project;
    let value = portable(&row).unwrap();
    assert!(value.get("digestKey").is_none());
    let d = site.destination();
    let problems = d.check(plan.clone(), value.clone()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 0);
    let stage = d.reserve(plan.clone(), value.clone()).await.unwrap();
    assert!(stage.ready.is_none());
    assert_ne!(stage.volumes.nvram, row.definition.nvram);
    for (name, (id, _)) in &stage.volumes.disks {
        assert_ne!(*id, row.definition.disks[name].volume);
    }
    assert!(site.vms.records().await.unwrap().is_empty());
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 1);
    drop(site);

    let site = boot(dir.path()).await;
    let d = site.destination();
    assert_eq!(
        stage.volumes,
        d.reserve(plan.clone(), value.clone())
            .await
            .unwrap()
            .volumes
    );
    let port = site
        .store
        .read(move |tx| {
            Ok(tx
                .get::<Incoming>(&vm.to_string())?
                .unwrap()
                .record
                .row
                .definition
                .forwards[0]
                .port())
        })
        .await
        .unwrap();
    let mut other = plan.source.peek_unverified().unwrap();
    other.vm = VmId::new(NOW, [7; 10]);
    other.chain = OwnerChain::new(other.chain.root, other.vm, plan.from);
    let competition = Move {
        vm: other.vm,
        operation: OperationId::new(NOW, [7; 10]),
        source: Signed::sign(&other, &key(2)).unwrap(),
        ..plan.clone()
    };
    let mut wanted = value.clone();
    wanted["spec"]["nics"]["lan"]["forwards"]["ssh"]["hostPort"] = port.into();
    let reasons = d.check(competition, wanted).await.unwrap();
    for reason in ["is in use", "reserved this VM"] {
        assert!(
            reasons
                .iter()
                .any(|problem| problem.detail.contains(reason)),
            "{reasons:?}"
        );
    }
    let content = Blake3::of(b"verified copy");
    let ready = d.verified(op, content).await.unwrap();
    let saved = d.reserve(plan.clone(), value.clone()).await.unwrap();
    assert_eq!(saved.ready, Some(ready.clone()));
    assert!(d.verified(op, Blake3::of(b"other copy")).await.is_err());
    let from = Store::in_memory().unwrap();
    let step = depart(&from, &site, move |moves, tx| {
        moves.begin(tx, plan)?;
        moves.blocked(tx, vm, op)?;
        moves.surrender(tx, op, content, ready, NOW)?;
        let Some((_, Phase::Surrendered { step, .. })) = lookup(tx, op)? else {
            panic!()
        };
        Ok(step)
    })
    .await;
    let mut other = step.peek_unverified().unwrap();
    other.content = Blake3::of(b"some other transfer");
    assert!(
        d.activate(op, Signed::sign(&other, &key(2)).unwrap())
            .await
            .is_err()
    );
    assert!(site.vms.records().await.unwrap().is_empty());
    let receipt = d.activate(op, step.clone()).await.unwrap();
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 0);
    let held = site
        .store
        .read(move |tx| tx.get::<VmRow>(&vm.to_string()))
        .await
        .unwrap()
        .unwrap()
        .record;
    assert!(is_arrival(&held));
    assert_eq!(held.definition.identity, row.definition.identity);
    assert_eq!(held.desired_power, DesiredPower::Stopped);
    assert_eq!(held.signed, receipt);
    assert_eq!(held.definition.nvram, stage.volumes.nvram);
    assert_ne!(held.digest_key, row.digest_key);
    assert_eq!(held.chain.this().node, site.roster.home());
    drop(site);
    let site = boot(dir.path()).await;
    assert_eq!(
        site.destination().activate(op, step.clone()).await.unwrap(),
        receipt
    );
    assert_eq!(
        site.vms.records().await.unwrap(),
        std::slice::from_ref(&receipt)
    );
    let next = OperationId::new(NOW, [4; 10]);
    let roster = site.roster.clone();
    let onward = Move {
        operation: next,
        vm,
        from: roster.home(),
        to: identity(3, "third").id,
        source: receipt.clone(),
    };
    site.store
        .write(move |tx| {
            let moves = Moves {
                node: &identity(1, "home"),
                roster: &roster,
            };
            moves.begin(tx, onward)?;
            moves.blocked(tx, vm, next)
        })
        .await
        .unwrap();
    let d = site.destination();
    assert!(
        d.activate(op, Signed::sign(&other, &key(2)).unwrap())
            .await
            .is_err()
    );
    let replay = d.activate(op, step.clone()).await.unwrap();
    assert_eq!(replay, receipt);
    depart(&from, &site, move |moves, tx| {
        moves.confirm(tx, op, &replay, NOW)
    })
    .await;

    let roster = site.roster.clone();
    site.store
        .write(move |tx| {
            let moves = Moves {
                node: &identity(1, "home"),
                roster: &roster,
            };
            moves.cancel(tx, next)
        })
        .await
        .unwrap();
    assert_eq!(d.activate(op, step).await.unwrap(), receipt);
    assert_eq!(
        site.store
            .read(move |tx| pending_release(tx, vm))
            .await
            .unwrap(),
        Some(next)
    );
    assert!(!site.host.requests().iter().any(|request| matches!(
        request,
        berth_privd_proto::HostRequest::Core(CoreRequest::ReleaseMove { .. })
    )));
}

#[tokio::test]
async fn checking_placement_finds_independent_blockers_without_making_a_reservation() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = boot(dir.path()).await;
    let (plan, row) = site.plan();
    let d = site.destination();
    let value = portable(&row).unwrap();
    let mut blocked = value.clone();
    let spec = &mut blocked["spec"];
    spec["placement"]["require"]["notOn"] = serde_json::json!(["home"]);
    spec["disks"]["data"]["storage"] = "missing".into();
    spec["disks"]["more"] = spec["disks"]["data"].clone();
    spec["disks"]["more"]["storage"] = "other".into();
    blocked["disks"]["more"] = 1.into();
    let devices = mint(
        Some(&row.definition.identity),
        &d.spec(&blocked).unwrap(),
        &mut rand::rng(),
    );
    blocked["identity"] = serde_json::to_value(devices).unwrap();
    let reasons = d.check(plan.clone(), blocked.clone()).await.unwrap();
    for detail in ["excluded", "pool missing", "pool other"] {
        assert!(
            reasons
                .iter()
                .any(|problem| problem.detail.contains(detail)),
            "{reasons:?}"
        );
    }
    assert!(d.reserve(plan.clone(), blocked).await.is_err());
    assert!(!site.host.requests().iter().any(|request| matches!(
        request,
        berth_privd_proto::HostRequest::Core(CoreRequest::AllocateUid { .. })
    )));
    let op = plan.operation;
    assert!(
        site.store
            .read(move |tx| lookup(tx, op))
            .await
            .unwrap()
            .is_none()
    );
    assert!(d.check(plan, value).await.unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_can_finish_after_a_crash_without_touching_a_later_attempt() {
    use berth_privd_proto::{HostRefusal, HostRequest, StorageRequest};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = boot(dir.path()).await;
    let (plan, row) = site.plan();
    let value = portable(&row).unwrap();
    let op = plan.operation;
    let project = plan.source.peek_unverified().unwrap().project;
    let stage = site
        .destination()
        .reserve(plan.clone(), value.clone())
        .await
        .unwrap();
    let mut changed = value.clone();
    changed["hadAgent"] = serde_json::json!(null);
    changed["askedBy"] = "somebody else".into();
    assert!(
        site.destination()
            .reserve(plan.clone(), changed)
            .await
            .is_err()
    );
    let first = plan.clone();
    let cancelled = depart(&Store::in_memory().unwrap(), &site, move |moves, tx| {
        moves.begin(tx, first)?;
        moves.cancel(tx, op)?;
        let Some((_, Phase::Cancelled(cancelled))) = lookup(tx, op)? else {
            panic!()
        };
        Ok(cancelled)
    })
    .await;
    site.host.refuse_next(
        |op| {
            matches!(
                op,
                HostRequest::Storage(StorageRequest::Volume(VolumeOp::Remove { .. }))
            )
        },
        HostRefusal::new(RefusalKind::Busy, "the writer is still stopping"),
    );
    assert!(
        site.destination()
            .discard(plan.clone(), cancelled.clone())
            .await
            .is_err()
    );
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 1);
    drop(site);

    let site = boot(dir.path()).await;
    let d = site.destination();
    assert!(d.reserve(plan.clone(), value.clone()).await.is_err());
    d.discard(plan.clone(), cancelled.clone()).await.unwrap();
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 0);
    let mut next = plan.clone();
    next.operation = OperationId::new(NOW, [2; 10]);
    let new = d.reserve(next.clone(), value.clone()).await.unwrap();
    assert_ne!(new.volumes, stage.volumes);
    d.discard(plan, cancelled).await.unwrap();
    assert_eq!(site.vms.incoming_in(&project).await.unwrap(), 1);
    assert_eq!(new.volumes, d.reserve(next, value).await.unwrap().volumes);
}

#[tokio::test]
async fn an_implicit_cpu_and_the_backend_pin_block_incompatible_moves() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = with_source(dir.path(), berth_types::Arch::Aarch64).await;
    let (plan, row) = site.plan();
    assert!(row.spec().arch.is_none());
    let mut value = portable(&row).unwrap();
    value["abi"]["backend"] = "vz".into();
    let destination = site.destination();
    let reasons = destination
        .check(plan.clone(), value.clone())
        .await
        .unwrap();
    for pair in [["aarch64", "x86_64"], ["vz", "fake"]] {
        assert!(
            reasons
                .iter()
                .any(|problem| pair.iter().all(|word| problem.detail.contains(word))),
            "{reasons:?}"
        );
    }
    assert!(destination.reserve(plan, value).await.is_err());
    assert!(!site.host.requests().iter().any(|request| matches!(
        request,
        berth_privd_proto::HostRequest::Core(CoreRequest::AllocateUid { .. })
    )));
}
