use std::{path::Path, sync::Arc};

use roost_auth::{Creator, OwnerChain, PolicyKind, PolicySpec, Signer, SystemAuthority};
use roost_host::FakeEffects;
use roost_hostfx::Paths;
use roost_privd_proto::HostMode;
use roost_service::{
    Backend, BackendSelection, Clock, Deps, FleetService, Late, NodeConfig, NodeIdentity,
    SomeServices, VmService,
    testing::{TestFleet, key},
};
use roost_store::Store;
use roost_types::{Arch, Epoch, Millis, NodeId, VmId};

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
    fleet: Arc<TestFleet>,
    host: Arc<FakeEffects>,
    roster: Arc<Roster>,
    vms: Arc<dyn VmService>,
    store: Store,
}

async fn boot(dir: &Path) -> Site {
    sites(dir, Arch::X86_64, Arch::X86_64).await
}

async fn sites(dir: &Path, source: Arch, target: Arch) -> Site {
    on_host(dir, source, target, target).await
}

async fn on_host(dir: &Path, source: Arch, target: Arch, live: Arch) -> Site {
    configured(dir, source, target, live, NodeConfig::default()).await
}

async fn configured(
    dir: &Path,
    source: Arch,
    target: Arch,
    live: Arch,
    config: NodeConfig,
) -> Site {
    let home = dir.to_str().unwrap().to_owned();
    let env = ["HOME", "XDG_RUNTIME_DIR"].map(|key| (key.to_owned(), home.clone()));
    let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
    let host = Arc::new(FakeEffects::new(paths).unwrap().with_arch(live));
    let store = Store::open(&dir.join("incoming.db")).unwrap();
    let deps = Deps {
        store: store.clone(),
        host: host.clone(),
        clock: Arc::new(SameGenesis),
        node: identity(1, "home"),
        config: Arc::new(config),
        late: Late::default(),
        backends: BackendSelection::new(HostMode::User, vec![Backend::Fake]).unwrap(),
    };
    let fleet = TestFleet::with_node_arch(deps.node.clone(), deps.clock.clone(), target);
    fleet.add_node_with_arch("away", 2, source);
    fleet.add_node("third", 3);
    let roster = fleet.roster();
    deps.late.fill_some(SomeServices {
        fleet: Some(fleet.clone()),
        ..SomeServices::default()
    });
    let services = crate::new(deps, SystemAuthority::for_wiring(), true)
        .await
        .unwrap();
    Site {
        fleet,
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
        let forms = include_str!("../forms/rows.json");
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
            switch_backend: None,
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
    let (plan, mut row) = site.plan();
    let (vm, op) = (plan.vm, plan.operation);
    let project = plan.source.peek_unverified().unwrap().project;
    let mut stop = StopRecord {
        reason: StopReason::Requested,
        detail: "as somebody wanted".to_owned(),
        incarnation: row.last_run.unwrap(),
        at: NOW,
    };
    row.last_stop = Some(stop.clone());
    // A node of an earlier version would refuse the VM for it.
    assert!(portable(&row).unwrap().get("idleStop").is_none());
    stop.reason = StopReason::Idle;
    row.last_stop = Some(stop.clone());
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
    assert_eq!(held.last_stop, Some(stop));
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
        switch_backend: None,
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
        roost_privd_proto::HostRequest::Core(CoreRequest::ReleaseMove { .. })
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
        roost_privd_proto::HostRequest::Core(CoreRequest::AllocateUid { .. })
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

/// The VM exists, so whether it stays is no longer up to the fleet. The owner of a node may want none
/// there all the same, and a create elsewhere is no way around that.
#[tokio::test]
async fn a_vm_that_stays_can_move_unless_the_destination_itself_wants_none() {
    let ephemeral = serde_json::json!({ "vm": { "persistent": false } });
    let hour = serde_json::json!({ "vm": { "ttlSeconds": 3600 } });
    let nothing = serde_json::json!({});
    for (of_fleet, of_project, of_node, refused) in [
        (&ephemeral, &nothing, &nothing, None),
        (&nothing, &ephemeral, &nothing, None),
        (&nothing, &nothing, &ephemeral, Some("persistent")),
        // Its end is another matter.
        (&hour, &nothing, &nothing, Some("ttlSeconds")),
    ] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let config = NodeConfig {
            limits: serde_json::from_value(of_node.clone()).unwrap(),
            ..NodeConfig::default()
        };
        let arch = Arch::X86_64;
        let site = configured(dir.path(), arch, arch, arch, config).await;
        let (plan, row) = site.plan();
        assert!(!row.spec().lifetime().is_ephemeral());
        let settings = serde_json::json!({
            "defaults": { "persistent": false },
            "limits": of_fleet, "projectLimits": { row.project.name.as_str(): of_project },
        });
        let settings = PolicySpec::Settings(serde_json::from_value(settings).unwrap());
        site.fleet.put("fleet", &settings);
        let problems = site.destination().check(plan, portable(&row).unwrap());
        let problems = problems.await.unwrap();
        let paths: std::collections::BTreeSet<_> = (problems.iter())
            .flat_map(|problem| problem.fields.iter().map(|field| field.path.as_str()))
            .collect();
        assert_eq!(paths, refused.into_iter().collect(), "{problems:?}");
        assert_eq!(problems.is_empty(), refused.is_none(), "{problems:?}");
    }
}

#[tokio::test]
async fn cancellation_can_finish_after_a_crash_without_touching_a_later_attempt() {
    use roost_privd_proto::{HostRefusal, HostRequest, RefusalKind, VolumeOp};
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
    // The disks go first, so the discard after the crash finds them missing.
    assert!(!stage.volumes.disks.is_empty());
    let id = stage.volumes.nvram;
    let last = HostRequest::from(VolumeOp::Remove { id });
    site.host.refuse_next(
        move |request| *request == last,
        HostRefusal::new(RefusalKind::Busy, "the writer is still stopping"),
    );
    assert!(
        site.destination()
            .discard(plan.clone(), cancelled.clone())
            .await
            .is_err()
    );
    let requests = site.host.requests();
    for &(id, _) in stage.volumes.disks.values() {
        assert!(requests.contains(&HostRequest::from(VolumeOp::Remove { id })));
    }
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
    let site = sites(dir.path(), Arch::Aarch64, Arch::X86_64).await;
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
    let mut reset = plan.clone();
    reset.switch_backend = Some(roost_api::SwitchBackend {
        to: "fake".parse().unwrap(),
        reset_efi: true,
    });
    let reasons = destination.check(reset, value.clone()).await.unwrap();
    assert!(names(&reasons, "arch"), "{reasons:?}");
    assert!(destination.reserve(plan, value).await.is_err());
    assert!(!site.host.requests().iter().any(|request| matches!(
        request,
        roost_privd_proto::HostRequest::Core(CoreRequest::AllocateUid { .. })
    )));
}

fn names(problems: &[Problem], path: &str) -> bool {
    let mut fields = problems.iter().flat_map(|problem| &problem.fields);
    fields.any(|field| field.path == path)
}

#[tokio::test]
async fn resetting_efi_checks_the_live_host_even_if_both_roster_entries_are_arm64() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = on_host(dir.path(), Arch::Aarch64, Arch::Aarch64, Arch::X86_64).await;
    let (mut plan, row) = site.plan();
    assert!(row.spec().arch.is_none());
    plan.switch_backend = Some(roost_api::SwitchBackend {
        to: "fake".parse().unwrap(),
        reset_efi: true,
    });
    let value = portable(&row).unwrap();
    let destination = site.destination();
    let reasons = destination
        .check(plan.clone(), value.clone())
        .await
        .unwrap();
    assert!(names(&reasons, "arch"), "{reasons:?}");
    assert!(destination.reserve(plan, value).await.is_err());
    assert!(!site.host.requests().iter().any(|request| matches!(
        request,
        roost_privd_proto::HostRequest::Core(CoreRequest::AllocateUid { .. })
    )));
}

/// What new VMs get here would end one that its owner meant to keep.
#[tokio::test]
async fn a_vm_from_an_older_node_arrives_with_the_lifetime_that_it_had() {
    // The first is how a node wrote it that did not know the timers yet.
    for words in [
        serde_json::json!({ "onExpire": "stop" }),
        serde_json::json!({ "persistent": true }),
    ] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let site = boot(dir.path()).await;
        let goes = serde_json::json!({ "defaults": { "persistent": false } });
        let goes = PolicySpec::Settings(serde_json::from_value(goes).unwrap());
        site.fleet.put("fleet", &goes);
        let (plan, row) = site.plan();
        let mut silent = portable(&row).unwrap();
        silent["spec"].as_object_mut().unwrap().remove("onExpire");
        let mut value = silent.clone();
        let spec = value["spec"].as_object_mut().unwrap();
        spec.extend(words.as_object().unwrap().clone());

        let destination = site.destination();
        let refused = destination.reserve(plan.clone(), silent).await;
        let refused = refused.err().unwrap().detail;
        assert!(refused.contains("cannot read"), "{refused}");
        let problems = destination.check(plan.clone(), value.clone()).await;
        assert_eq!(problems.unwrap(), [], "{words}");
        let vm = plan.vm.to_string();
        destination.reserve(plan, value).await.unwrap();
        let read = site.store.read(move |tx| tx.get::<Incoming>(&vm)).await;
        let row = read.unwrap().unwrap().record.row;
        let stays = roost_spec::Lifetime::Persistent { stop_after: None };
        assert_eq!(row.spec().lifetime(), stays, "{words}");
        assert!(!row.definition.origins.contains_key("persistent"));
    }
}

#[tokio::test]
async fn an_arrival_with_fresh_efi_requires_the_exact_target_and_keeps_its_store_on_resume() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let site = sites(dir.path(), Arch::Aarch64, Arch::Aarch64).await;
    let (mut plan, mut row) = site.plan();
    let to = "fake".parse().unwrap();
    plan.switch_backend = Some(roost_api::SwitchBackend {
        to,
        reset_efi: false,
    });
    let destination = site.destination();
    let mut nested = portable(&row).unwrap();
    nested["spec"]["cpu"]["nested"] = true.into();
    let mut exact = plan.clone();
    exact.switch_backend = None;
    for (plan, is_blocked) in [(plan.clone(), true), (exact, false)] {
        let reasons = destination.check(plan, nested.clone()).await.unwrap();
        assert_eq!(names(&reasons, "cpu.nested"), is_blocked, "{reasons:?}");
    }
    let spec = serde_json::json!({
        "persistent":true,
        "placement":{"require":{"backend":"vz"}},
        "disks":{"data":{"size":1,"source":"blank"}},
        "nics":{},
        "agent":{"install":"off"},
        "runStrategy":"manual"
    });
    let spec = CompleteSpec::built_in(serde_json::from_value(spec).unwrap());
    row.definition.identity = mint(None, &spec, &mut rand::rng());
    row.definition.has = Granted {
        caps: spec.needs().caps.into_keys().collect(),
        ..Granted::default()
    };
    row.definition.abi.as_mut().unwrap().backend = "vz".into();
    row.definition.seed = None;
    row.definition.origins.clear();
    row.definition.spec = spec;
    let mut source = plan.source.peek_unverified().unwrap();
    source.spec_hash = recorded_hash(&row.digest_key, row.spec());
    plan.source = Signed::sign(&source, &key(2)).unwrap();
    let value = portable(&row).unwrap();
    let reasons = destination
        .check(plan.clone(), value.clone())
        .await
        .unwrap();
    assert!(reasons.is_empty(), "{reasons:?}");
    assert!(
        destination
            .reserve(plan.clone(), value.clone())
            .await
            .is_err()
    );
    let mut strict = plan.clone();
    strict.switch_backend = None;
    assert!(
        destination
            .reserve(strict.clone(), value.clone())
            .await
            .is_err()
    );
    plan.switch_backend.as_mut().unwrap().reset_efi = true;
    let mut unknown = value.clone();
    unknown["has"]
        .as_array_mut()
        .unwrap()
        .push("identity.future".into());
    assert!(destination.reserve(plan.clone(), unknown).await.is_err());
    let staged = destination
        .reserve(plan.clone(), value.clone())
        .await
        .unwrap();
    assert_ne!(staged.volumes.nvram, row.definition.nvram);
    assert_eq!(
        staged.volumes.fresh_efi_for.as_ref().unwrap().as_str(),
        "fake"
    );
    drop(site);
    let site = sites(dir.path(), Arch::Aarch64, Arch::Aarch64).await;
    let destination = site.destination();
    assert!(destination.reserve(strict, value.clone()).await.is_err());
    let resumed = destination
        .reserve(plan.clone(), value.clone())
        .await
        .unwrap();
    assert_eq!(staged.volumes, resumed.volumes);
    let ready = destination
        .verified(plan.operation, Blake3::of(b"copy"))
        .await
        .unwrap();
    let retry = destination.reserve(plan.clone(), value).await.unwrap();
    assert_eq!(retry.ready, Some(ready));
    let saved = site
        .store
        .read(move |tx| Incoming::load(tx, &plan))
        .await
        .unwrap()
        .row;
    assert_eq!(saved.definition.identity, row.definition.identity);
    assert_eq!(saved.definition.has, row.definition.has);
    assert_eq!(saved.definition.abi.unwrap().backend, "fake");
    assert_eq!(saved.chain, source.chain);
    assert_eq!(saved.project, source.project);
    assert_eq!(saved.desired_power, DesiredPower::Stopped);
    assert!(site.vms.records().await.unwrap().is_empty());
}
