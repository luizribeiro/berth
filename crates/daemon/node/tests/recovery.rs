//! What the node does when nobody asks: after a crash, when a VM ends, and when its time is up.
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    collections::BTreeSet,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use roost_api::{
    Applied, Condition, DesiredPower, OpState, Operation, PatchVm, PeerKind, Problem, ProblemCode,
    StopReason, Verdict, Vm, VmStatus,
};
use roost_auth::{AllowReason, Permit, Privilege, Signer as _, SystemTask, Target};
use roost_fleet_core::{ReserveReply, Roster};
use roost_host::{FakeEffects, HostEffects};
use roost_privd_proto::{CoreRequest, HostRefusal, HostRequest, PoolId, RefusalKind, UnitVerb};
use roost_service::{
    Clock as _, DeleteOptions, FleetService as _, NodeIdentity, PowerOptions, PowerVerb,
    StorageService as _, WriteOptions,
    moving::{Move, Moves, Phase, lookup, pending_release, released},
    testing::key,
};
use roost_spec::VmPhase;
use roost_store::{Store, StoreError, Tx};
use roost_types::{
    Blake3, GiB, Millis, NodeId, ObjectId, OperationId, ReservationId, UniqueName, VmId, VmRef,
};
use serde_json::{Value, json};

use common::{Cut, Node, World, create, id, killed_everywhere, name, roostd};

#[tokio::test]
async fn an_incompatible_journal_blocks_startup_even_without_vms() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct OtherOperation;

    impl roost_store::Record for OtherOperation {
        const KIND: &'static str = "operation";
        const SCHEMA: u16 = 8;

        fn key(&self) -> String {
            "finished".to_owned()
        }
    }

    let world = World::new();
    world
        .store
        .write(|tx| tx.put(&OtherOperation, roost_store::Expect::Absent))
        .await
        .unwrap();
    let authority = roost_auth::SystemAuthority::for_wiring();
    let Err(problem) = roost_node::new(world.deps(), authority, true).await else {
        panic!("started with an incompatible operation journal");
    };
    assert!(
        problem.detail.contains("operation finished has schema 8"),
        "{problem}"
    );
}

fn spec() -> Value {
    json!({
        "disks": { "data": { "source": "blank", "size": 1 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "web" },
    })
}

async fn delete(node: &Node, vm: VmId) -> Operation {
    let permit = node.on("vm.delete", vm).await;
    let delete = node.vms.delete(&permit, DeleteOptions::default());
    delete.await.unwrap()
}

async fn begin_power(node: &Node, vm: VmId, verb: PowerVerb) -> Operation {
    let permit = node.on(verb.op(), vm).await;
    let power = node.vms.power(&permit, verb, PowerOptions::default());
    power.await.unwrap()
}

async fn begin_change(node: &Node, vm: VmId, spec: Value) -> Operation {
    let patch = PatchVm {
        switch_backend: None,
        labels: None,
        spec: Some(spec),
    };
    let (vms, permit) = (node.vms.clone(), node.on("vm.patch", vm).await);
    let change = async move {
        let _ = vms.patch(&permit, patch, WriteOptions::default()).await;
    };
    begun_by(node, change).await
}

/// The operation of a call that waits for it, which may never end.
async fn begun_by(node: &Node, call: impl Future<Output = ()> + Send + 'static) -> Operation {
    let known = node.vms.operations(&node.admin()).await.unwrap();
    tokio::spawn(call);
    node.eventually("the change begins", async || {
        let all = node.vms.operations(&node.admin()).await.unwrap();
        let is_new = |new: &Operation| known.iter().all(|known| known.id != new.id);
        all.into_iter().find(is_new)
    })
    .await
}

/// Every operation ended well, and deleting the VM leaves nothing.
async fn all_is_well(world: &World, node: &Node, vm: VmId) {
    node.settled(vm, VmPhase::Running).await;
    for operation in node.vms.operations(&node.admin()).await.unwrap() {
        assert_eq!(operation.state, OpState::Succeeded, "{operation:?}");
    }
    let operation = delete(node, vm).await;
    assert_eq!(node.finished(&operation).await.error, None);
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

#[test]
fn a_create_survives_a_crash_at_any_point() {
    let body = create("web", spec());
    let kills = killed_everywhere(
        World::new,
        async |_, node| node.new_id(),
        async |node, vm| node.begin(vm, body.clone()).await.operation,
        async |world, node, vm| {
            // The client saw no answer, so it asks again.
            let again = node.reserve(vm, &body).await.unwrap();
            assert!(matches!(again, ReserveReply::Existing(_)), "{again:?}");
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 5, "{kills}");
}

#[test]
fn a_restart_with_new_hardware_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| {
            node.add_volume("photos", 1).await;
            let mut spec = spec();
            spec["disks"]["photos"] = json!({ "source": { "volume": "photos" } });
            let vm = id(&node.create("web", spec).await);
            let patch = json!({ "disks": { "photos": null } });
            let patched = node.patch(vm, patch, WriteOptions::default());
            patched.await.unwrap();
            vm
        },
        async |node, vm| begin_power(node, vm, PowerVerb::Restart).await,
        async |world, node, vm| {
            let vm = node.settled(vm, VmPhase::Running).await;
            assert_eq!(vm.status.pending_restart, Vec::<String>::new());
            let photos = json!({ "disks": { "photos": { "source": { "volume": "photos" } } } });
            let other = node.create("other", photos).await;
            let operation = delete(node, id(&other)).await;
            node.finished(&operation).await;
            let operation = delete(node, id(&vm)).await;
            assert_eq!(node.finished(&operation).await.error, None);
            assert_eq!(world.leftovers().len(), 2, "only the volume and its record");
        },
    );
    assert!(kills > 4, "{kills}");
}

#[test]
fn a_start_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| {
            let mut spec = spec();
            spec["runStrategy"] = json!("manual");
            id(&node.create("web", spec).await)
        },
        async |node, vm| begin_power(node, vm, PowerVerb::Start).await,
        all_is_well,
    );
    assert!(kills > 1, "{kills}");
}

#[test]
fn a_stop_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| id(&node.create("web", spec()).await),
        async |node, vm| begin_power(node, vm, PowerVerb::Stop).await,
        async |world, node, vm| {
            let stopped = node.settled(vm, VmPhase::Stopped).await;
            assert_eq!(stopped.status.desired_power, DesiredPower::Stopped);
            node.power(vm, PowerVerb::Start).await;
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 0, "{kills}");
}

#[test]
fn a_change_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| id(&node.create("web", spec()).await),
        async |node, vm| {
            let more = json!({
                "memory": { "mib": 512 },
                "disks": { "more": { "source": "blank", "size": 1 } },
            });
            begin_change(node, vm, more).await
        },
        async |world, node, vm| {
            let changed = node.settled(vm, VmPhase::Running).await;
            assert_eq!(changed.status.pending_restart, ["disks.more", "memory.mib"]);
            let restarted = node.power(vm, PowerVerb::Restart).await;
            assert_eq!(restarted.status.pending_restart, Vec::<String>::new());
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 1, "{kills}");
}

/// The disk has a record as a volume, which has to say how large it is as well.
#[test]
fn the_growth_of_a_volume_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| {
            let vm = id(&node.create("web", spec()).await);
            let without = json!({ "disks": { "data": null } });
            let patched = node.patch(vm, without, WriteOptions::default());
            patched.await.unwrap();
            vm
        },
        async |node, vm| {
            let larger = json!({ "disks": { "data": { "source": "blank", "size": 3 } } });
            begin_change(node, vm, larger).await
        },
        async |world, node, vm| {
            node.settled(vm, VmPhase::Running).await;
            let volumes = world.storage.volumes(&node.admin()).await.unwrap();
            let sizes: Vec<_> = volumes.iter().map(|volume| volume.spec.size).collect();
            assert_eq!(sizes, [GiB(3)]);
        },
    );
    assert!(kills > 1, "{kills}");
}

/// The guest reads its host name from a disk that the host writes.
#[test]
fn a_new_name_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| {
            let vm = node.create("web", json!({ "cloudInit": {} })).await;
            id(&vm)
        },
        async |node, vm| {
            let (vms, permit) = (node.vms.clone(), node.on("vm.rename", vm).await);
            let rename = async move {
                let _ = vms.rename(&permit, name("shop")).await;
            };
            begun_by(node, rename).await
        },
        async |world, node, vm| {
            let renamed = node.settled(vm, VmPhase::Running).await;
            assert_eq!(renamed.metadata.name, name("shop"));
            assert_eq!(world.host.name_in_seed(vm), name("shop"));
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 1, "{kills}");
}

#[test]
fn a_clone_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| {
            let vm = id(&node.create("web", spec()).await);
            node.power(vm, PowerVerb::Stop).await;
            vm
        },
        async |node, vm| {
            let permit = node.on_credentials("vm.clone", vm).await;
            let clone = node.copy(&permit, vm, node.a_clone("copy"));
            clone.await.unwrap().operation
        },
        async |world, node, vm| {
            let all = node.vms.list(&node.admin()).await.unwrap();
            let copy = all.iter().map(id).find(|copy| *copy != vm).unwrap();
            for vm in [vm, copy] {
                node.settled(vm, VmPhase::Stopped).await;
                node.power(vm, PowerVerb::Start).await;
            }
            let operation = delete(node, copy).await;
            assert_eq!(node.finished(&operation).await.error, None);
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills > 3, "{kills}");
}

#[test]
fn a_delete_survives_a_crash_at_any_point() {
    let kills = killed_everywhere(
        World::new,
        async |_, node| id(&node.create("web", spec()).await),
        delete,
        async |world, node, vm| {
            node.eventually("the VM is gone", async || {
                let all = node.vms.list(&node.admin()).await.unwrap();
                all.is_empty().then_some(())
            })
            .await;
            assert_eq!(world.leftovers(), Vec::<String>::new());
            node.eventually("its grants know", async || {
                let released = world.workload.released.lock().unwrap();
                released.contains(&vm).then_some(())
            })
            .await;
        },
    );
    assert!(kills > 3, "{kills}");
}

struct MoveJournal {
    path: PathBuf,
    node: NodeIdentity,
    roster: Arc<Roster>,
}

impl MoveJournal {
    // Each step must be possible from only the state that survived the last crash.
    fn run<R: Send + 'static>(
        &self,
        apply: impl FnOnce(Moves<'_>, &mut Tx<'_>) -> Result<R, StoreError> + Send + 'static,
    ) -> R {
        let node = self.node.clone();
        let roster = self.roster.clone();
        let store = Store::open(&self.path).unwrap();
        roostd(store.write(move |tx| {
            let moves = Moves {
                node: &node,
                roster: &roster,
            };
            apply(moves, tx)
        }))
        .unwrap()
    }
}

#[test]
fn after_a_crash_only_a_cancelled_move_releases_its_own_host_block() {
    let world = World::new();
    let (vm, record, from, to, roster) = roostd(async {
        let (node, fleet) = world.boot_in_fleet().await;
        let vm = id(&node.create("web", json!({})).await);
        node.power(vm, PowerVerb::Stop).await;
        let record = node.vms.records().await.unwrap().pop().unwrap();
        let to = NodeIdentity {
            id: fleet.add_node("shed", 2),
            name: name("shed"),
            signer: Arc::new(key(2)),
            transport_key: [2; 32],
        };
        (vm, record, node.deps.node, to, fleet.roster())
    });
    let dir = tempfile::tempdir().unwrap();
    let journal = |node: NodeIdentity| MoveJournal {
        path: dir.path().join(node.name.as_str()),
        node,
        roster: roster.clone(),
    };
    let now = world.clock.now();
    let source = journal(from);
    let target = journal(to);
    let plan = |operation| Move {
        switch_backend: None,
        operation,
        vm,
        from: source.node.id,
        to: target.node.id,
        source: record.clone(),
    };
    let host = || FakeEffects::new(world.host.paths().clone()).unwrap();
    let block = |operation| HostRequest::from(CoreRequest::BlockMove { vm, operation });
    let release = |operation| HostRequest::from(CoreRequest::ReleaseMove { vm, operation });
    let unit = |verb| HostRequest::from(CoreRequest::Unit { vm, verb });
    let old = OperationId::new(now, [1; 10]);
    let next = OperationId::new(now, [2; 10]);
    let first = plan(old);
    source.run(move |moves, tx| moves.begin(tx, first));
    roostd(host().call(block(old))).unwrap();

    // Even an unacknowledged block can persist on the host.
    source.run(move |moves, tx| moves.cancel(tx, old));
    let pending = || source.run(move |_, tx| pending_release(tx, vm)).unwrap();
    let token = pending();
    assert_eq!(token, old);
    let refused = |request| {
        assert_eq!(
            roostd(host().call(request)).unwrap_err().kind,
            RefusalKind::Busy
        )
    };
    refused(release(next));
    refused(unit(UnitVerb::Start));
    roostd(host().call(release(token))).unwrap();

    // A lost release reply must be safe to retry after both processes restart.
    let token = pending();
    roostd(host().call(release(token))).unwrap();
    let signed = record.clone();
    source.run(move |moves, tx| {
        assert!(moves.may_start(tx, &signed).is_err());
        released(tx, vm, token)?;
        moves.may_start(tx, &signed)
    });
    {
        let restarted = host();
        let stop = UnitVerb::Stop {
            graceful: Millis(0),
        };
        roostd(restarted.call(unit(UnitVerb::Start))).unwrap();
        assert!(roostd(restarted.connect_ctl(vm)).is_ok());
        roostd(restarted.call(unit(stop))).unwrap();
    }

    let second = plan(next);
    let copy = second.clone();
    source.run(move |moves, tx| moves.begin(tx, second));
    roostd(host().call(block(next))).unwrap();
    source.run(move |moves, tx| moves.blocked(tx, vm, next));
    let reservation = ReservationId::new(now, [3; 10]);
    let content = Blake3::of(b"verified disks and definition");
    target.run(move |moves, tx| moves.reserve(tx, copy, reservation));
    target.run(move |moves, tx| {
        moves.verified(tx, next, reservation, content, Blake3::of(b"target spec"))
    });
    let (_, Phase::Verified(ready)) = target.run(move |_, tx| lookup(tx, next)).unwrap() else {
        panic!("the target must retain its signed receipt")
    };
    source.run(move |moves, tx| moves.surrender(tx, next, content, ready, now));

    source.run(move |moves, tx| {
        assert!(matches!(
            lookup(tx, next)?,
            Some((_, Phase::Surrendered { .. }))
        ));
        assert!(matches!(moves.cancel(tx, next), Err(StoreError::Stale)));
        assert_eq!(pending_release(tx, vm)?, None);
        assert!(moves.may_start(tx, &record).is_err());
        Ok(())
    });
    refused(release(old));
    refused(unit(UnitVerb::Start));
}

#[test]
fn a_vm_outlives_roostd() {
    let world = World::new();
    let before = roostd(async { world.boot().await.create("web", spec()).await });
    let after = roostd(async {
        let node = world.boot().await;
        let vm = node.vm(id(&before)).await;
        // Its port is still its own.
        let other = node.create("other", spec()).await;
        assert_ne!(other.status.forwards[0].host, vm.status.forwards[0].host);
        vm
    });
    // A roostd has not seen who used the VM before it was there.
    let lasting = |vm: Vm| VmStatus {
        idle: None,
        ..vm.status
    };
    assert_eq!(lasting(after), lasting(before));
    assert_eq!(world.host.starts(), 2);
}

#[tokio::test]
async fn stops_that_somebody_asked_for_make_no_restart_slower() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({ "runStrategy": "always" })).await;
    for _ in 0..4 {
        let stopped = node.power(id(&vm), PowerVerb::Stop).await;
        assert_eq!(stopped.status.restart_at, None);
        // The node looks at its VMs after each operation, and sees this one down.
        tokio::time::sleep(Duration::from_millis(100)).await;
        node.power(id(&vm), PowerVerb::Start).await;
    }
    world.host.fake.exit(&id(&vm), 1).unwrap();
    let restart_at = node.eventually("the node saw the end", async || {
        node.vm(id(&vm)).await.status.restart_at
    });
    let wait = restart_at.await.saturating_sub(world.clock.now());
    assert!(wait.0 <= 1_000, "{wait}");
    again(&node, &vm).await;
}

#[tokio::test]
async fn a_vm_that_ends_by_itself_is_started_as_its_strategy_says() {
    let world = World::new();
    let node = world.boot().await;
    let vm = |strategy: &str| json!({ "runStrategy": strategy });
    let always = node.create("always", vm("always")).await;
    let on_failure = node.create("on-failure", vm("rerunOnFailure")).await;
    let failing = node.create("failing", vm("rerunOnFailure")).await;
    let manual = node.create("manual", vm("always")).await;
    node.power(id(&manual), PowerVerb::Stop).await;

    for (vm, status) in [(&always, 0), (&on_failure, 0), (&failing, 1)] {
        world.host.fake.exit(&id(vm), status).unwrap();
    }
    let again = async |vm: &Vm| again(&node, vm).await;
    let last_stop = |vm: &Vm| vm.status.last_stop.clone().unwrap().reason;
    assert_eq!(last_stop(&again(&always).await), StopReason::Guest);
    assert_eq!(last_stop(&again(&failing).await), StopReason::Crashed);
    let down = node.vm(id(&on_failure)).await;
    assert_eq!(down.status.phase, VmPhase::Stopped);
    assert_eq!(last_stop(&down), StopReason::Guest);
    let stopped = node.vm(id(&manual)).await;
    assert_eq!(stopped.status.phase, VmPhase::Stopped);

    let system = |record: &roost_api::AuditRecord| {
        let task = SystemTask::Reconcile;
        record.peer == PeerKind::System
            && record.op == "vm.start"
            && record.verdict
                == Verdict::Allow {
                    reason: AllowReason::System(task),
                }
    };
    let audit = node.audit().await;
    assert_eq!(audit.iter().filter(|record| system(record)).count(), 2);
}

#[test]
fn vms_come_back_after_the_host_went_down() {
    let world = World::new();
    let (always, manual) = roostd(async {
        let node = world.boot().await;
        let always = node
            .create("always", json!({ "runStrategy": "always" }))
            .await;
        let manual = json!({ "runStrategy": "manual" });
        let manual = node.create("manual", manual).await;
        node.power(id(&manual), PowerVerb::Start).await;
        // The node has to see the run before it can miss it.
        world.host.looked().await;
        (id(&always), id(&manual))
    });
    world.host.reboot(&[always, manual]);
    roostd(async {
        let node = world.boot().await;
        let vm = node.settled(always, VmPhase::Running).await;
        let stop = vm.status.last_stop.unwrap();
        assert_eq!(stop.reason, StopReason::HostShutdown);
        let vm = node.settled(manual, VmPhase::Stopped).await;
        let stop = vm.status.last_stop.unwrap();
        assert_eq!(stop.reason, StopReason::HostShutdown);
    });
}

#[tokio::test]
async fn a_vm_ends_when_its_time_is_up() {
    let world = World::new();
    let node = world.boot().await;
    let short = json!({ "ttlSeconds": 3600, "onExpire": "delete" });
    let vm = id(&node.create("web", short).await);
    let other = id(&node.create("other", json!({ "ttlSeconds": 7200 })).await);
    // A manager does not keep it from ending.
    let adopt = WriteOptions {
        manager: Some(name("nix").into()),
        adopt: true,
        ..WriteOptions::default()
    };
    node.patch(vm, json!({}), adopt).await.unwrap();
    world.clock.pass(Millis(3_601_000));
    node.eventually("the VM is gone", async || {
        let all = node.vms.list(&node.admin()).await.unwrap();
        (all.len() == 1 && id(&all[0]) == other).then_some(())
    })
    .await;
    node.eventually("its grants know", async || {
        (*world.workload.released.lock().unwrap() == [vm]).then_some(())
    })
    .await;
    let reaped = node.audit().await.into_iter().find(|record| {
        let reason = AllowReason::System(SystemTask::TtlReaper);
        record.verdict == Verdict::Allow { reason }
    });
    let reaped = reaped.unwrap();
    assert_eq!((reaped.op.as_str(), reaped.principal), ("vm.delete", None));
    assert!(reaped.target.contains(&vm.to_string()));
}

/// The VM of a guest, which takes its time.
async fn slow_child(node: &Node, called: &str) -> VmId {
    let slow = json!({
        "ttlSeconds": 3600, "onExpire": "delete", "stop": { "gracefulTimeoutSeconds": 3000 },
    });
    let vm = id(&node.create(called, slow).await);
    node.settled(vm, VmPhase::Running).await;
    let parent = node.new_id();
    let grant = UniqueName {
        name: name("agents"),
        id: ObjectId::DRAFT,
    };
    node.rewrite(vm, move |row| {
        let links = row["chain"]["links"].as_array_mut().unwrap();
        let mut root = links[0].clone();
        root["vm"] = json!(parent);
        links[0]["grant"] = json!(grant);
        links.insert(0, root);
    })
    .await;
    vm
}

#[tokio::test]
async fn a_slow_end_adds_at_most_a_minute_to_what_a_grant_allows() {
    let world = World::new();
    let node = world.boot().await;
    let (reaped, stopped) = (
        slow_child(&node, "reaped").await,
        slow_child(&node, "stopped").await,
    );
    let slow = json!({ "stop": { "gracefulTimeoutSeconds": 3000 } });
    let own = id(&node.create("own", slow).await);
    node.settled(own, VmPhase::Running).await;
    let patience = |vm: VmId| {
        let requests = world.host.fake.requests();
        let graceful = requests.iter().find_map(|request| match request {
            HostRequest::Core(CoreRequest::Unit {
                verb: UnitVerb::Stop { graceful },
                vm: of,
                ..
            }) if *of == vm => Some(graceful.0),
            _ => None,
        });
        graceful.unwrap()
    };

    world.clock.pass(Millis(3_500_000));
    for vm in [stopped, own] {
        let permit = node.on("vm.stop", vm).await;
        let options = PowerOptions {
            graceful: Some(Millis(3_600_000)),
            ..PowerOptions::default()
        };
        let stop = node.vms.power(&permit, PowerVerb::Stop, options).await;
        assert_eq!(node.finished(&stop.unwrap()).await.error, None);
    }
    // The time that the test takes itself is missing.
    let left = patience(stopped);
    assert!((100_000..=160_000).contains(&left), "{left}");
    assert_eq!(patience(own), 3_600_000);

    world.clock.pass(Millis(101_000));
    node.eventually("the VMs of guests are gone", async || {
        (node.vms.list(&node.admin()).await.unwrap().len() == 1).then_some(())
    })
    .await;
    assert_eq!(patience(reaped), 60_000);
}

#[tokio::test]
async fn a_vm_that_stays_is_stopped_when_its_time_is_up() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    node.settled(vm, VmPhase::Running).await;
    let lifetime = async |seconds: u32| {
        let change = json!({ "ttlSeconds": seconds });
        let changed = node.patch(vm, change, WriteOptions::default()).await;
        changed.unwrap()
    };
    lifetime(3600).await;
    world.clock.pass(HOUR);
    let stopped = node.settled(vm, VmPhase::Stopped).await;
    let reason = stopped.status.last_stop.unwrap().reason;
    assert_eq!(reason, StopReason::Expired);
    assert_eq!(stopped.status.desired_power, DesiredPower::Stopped);

    let start = async || {
        let permit = node.on("vm.start", vm).await;
        let options = PowerOptions::default();
        node.vms.power(&permit, PowerVerb::Start, options).await
    };
    assert_eq!(start().await.unwrap_err().code, ProblemCode::Conflict);
    // An end that is over already is no time to delete it either.
    let delete = json!({ "onExpire": "delete" });
    let refused = node.patch(vm, delete, WriteOptions::default()).await;
    assert_eq!(refused.unwrap_err().fields[0].path, "deleteAfterSeconds");
    lifetime(7200).await;
    start().await.unwrap();
    node.settled(vm, VmPhase::Running).await;
}

/// The end of the VMs below, a moment later.
const HOUR: Millis = Millis(3_601_000);

/// Makes a VM that ends after an hour and has so much memory that no second one fits next to it.
/// Returns a request for that one.
async fn the_only_one(node: &Node) -> (VmId, Value) {
    let advert = node.admission.advert().await.unwrap();
    let facts = advert.peek_unverified().unwrap().facts().unwrap();
    let most = facts.capacity.memory.0;
    let mut spec = json!({ "memory": { "mib": most / 2 + 1 }, "ttlSeconds": 3600 });
    let vm = id(&node.create("first", spec.clone()).await);
    node.settled(vm, VmPhase::Running).await;
    spec["ttlSeconds"] = Value::Null;
    (vm, create("second", spec))
}

async fn fits(node: &Node, create: &Value) -> bool {
    let reply = node.reserve(node.new_id(), create).await.unwrap();
    matches!(reply, ReserveReply::Reserved(_))
}

async fn start(node: &Node, vm: VmId) -> Result<Operation, Problem> {
    let permit = node.on("vm.start", vm).await;
    let options = PowerOptions::default();
    node.vms.power(&permit, PowerVerb::Start, options).await
}

#[tokio::test]
async fn a_vm_whose_time_is_up_leaves_its_memory_to_others() {
    for stops_before in [false, true] {
        let world = World::new();
        let node = world.boot().await;
        let (vm, second) = the_only_one(&node).await;
        if stops_before {
            node.power(vm, PowerVerb::Stop).await;
        }
        let fits = async || fits(&node, &second).await;
        assert!(!fits().await);
        world.clock.pass(HOUR);
        node.eventually("the memory is free", async || fits().await.then_some(()))
            .await;

        let longer = async || {
            let change = json!({ "ttlSeconds": 7200 });
            node.patch(vm, change, WriteOptions::default()).await
        };
        longer().await.unwrap();
        let refused = start(&node, vm).await.unwrap_err();
        assert_eq!(refused.code, ProblemCode::NoCapacity);
        // The reservation lapses.
        world.clock.pass(Millis(16_000));
        start(&node, vm).await.unwrap();
        assert!(!fits().await);
    }
}

/// The host asks nobody when it boots, so there would be two VMs with the same memory.
#[test]
fn a_vm_whose_memory_others_have_starts_with_its_host_only_through_roostd() {
    let world = World::new();
    world.host.has_autostart();
    let by_host = |vm| world.host.starts_with_host(vm);
    let forgets = |request: &HostRequest| {
        let HostRequest::Core(CoreRequest::SetAutostart { autostart, .. }) = request else {
            return false;
        };
        autostart.is_none()
    };
    let (first, second) = roostd(async {
        let node = world.boot().await;
        let (first, second) = the_only_one(&node).await;
        let with_host = json!({
            "autostart": { "enabled": true, "order": 1 },
            "runStrategy": "manual",
        });
        patch(&node, first, with_host).await.unwrap();
        assert!(by_host(first));
        world.host.fake.exit(&first, 0).unwrap();
        node.settled(first, VmPhase::Stopped).await;

        let forget = world.host.hold_next(forgets);
        world.clock.pass(HOUR);
        forget.reached.notified().await;
        assert!(!fits(&node, &second).await, "the host still starts it");
        forget.open.notify_one();
        node.eventually("the memory is free", async || {
            fits(&node, &second).await.then_some(())
        })
        .await;
        // The reservation lapses.
        world.clock.pass(Millis(16_000));
        let second = node.begin(node.new_id(), second).await;
        node.finished(&second.operation).await;
        let said = world.host.autostarts_of(first).len();
        for change in [
            json!({ "ttlSeconds": null }),
            json!({ "cpu": { "vcpus": 2 } }),
            json!({ "autostart": { "enabled": true, "order": 2 } }),
        ] {
            patch(&node, first, change).await.unwrap();
        }
        let said = world.host.autostarts_of(first).split_off(said);
        assert!(!said.is_empty() && !said.contains(&true), "{said:?}");
        (first, id(&second.vm))
    });
    world.host.reboot(&[first, second]);
    roostd(async {
        let node = world.boot().await;
        node.settled(second, VmPhase::Running).await;
        node.eventually("roostd tried", async || {
            let conditions = node.vm(first).await.status.conditions;
            let failed = conditions.iter().any(|now| now.message.contains("memory"));
            failed.then_some(())
        })
        .await;
        assert!(!by_host(first));
        let less = json!({ "memory": { "mib": 256 } });
        patch(&node, second, less).await.unwrap();
        node.power(second, PowerVerb::Restart).await;
        world.clock.pass(Millis(300_000));
        node.settled(first, VmPhase::Running).await;
        node.eventually("it starts with its host again", async || {
            by_host(first).then_some(())
        })
        .await;
    });
}

#[test]
fn a_look_that_comes_late_does_not_start_a_vm_with_its_host_again() {
    let world = World::new();
    world.host.has_autostart();
    roostd(async {
        let node = world.boot().await;
        let look = world.host.hold_next(|request| {
            let HostRequest::Core(CoreRequest::SetAutostart { autostart, .. }) = request else {
                return false;
            };
            autostart.is_some()
        });
        let spec = json!({ "autostart": { "enabled": true, "order": 1 } });
        let vm = id(&node.create("web", spec).await);
        look.reached.notified().await;
        let off = json!({ "autostart": null });
        patch(&node, vm, off).await.unwrap();
        assert!(!world.host.starts_with_host(vm));
        look.open.notify_one();
        node.eventually("the host hears what holds", async || {
            let said = world.host.autostarts_of(vm);
            said.ends_with(&[false, true, false]).then_some(())
        })
        .await;
    });
}

async fn patch(node: &Node, vm: VmId, change: Value) -> Result<Applied<Vm>, Problem> {
    node.patch(vm, change, WriteOptions::default()).await
}

fn is_stop(request: &HostRequest) -> bool {
    let unit = match request {
        HostRequest::Core(CoreRequest::Unit { verb, .. }) => verb,
        _ => return false,
    };
    matches!(unit, UnitVerb::Stop { .. })
}

#[test]
fn a_vm_that_runs_on_after_its_time_keeps_its_memory() {
    let world = World::new();
    let (vm, second) = roostd(async {
        let node = world.boot().await;
        let (vm, second) = the_only_one(&node).await;
        let refusal = HostRefusal::new(RefusalKind::Io, "the unit does not stop");
        world.host.fake.refuse_next(is_stop, refusal);
        world.clock.pass(HOUR);
        node.eventually("the stop failed", async || {
            let status = node.vm(vm).await.status;
            let failed = !status.conditions.is_empty() && status.lock.is_none();
            failed.then_some(())
        })
        .await;
        assert!(!fits(&node, &second).await);
        (vm, second)
    });
    roostd(async {
        let guest_takes_its_time = world.host.hold_next(is_stop);
        let node = world.boot().await;
        guest_takes_its_time.reached.notified().await;
        assert!(!fits(&node, &second).await);
        guest_takes_its_time.open.notify_one();
        node.settled(vm, VmPhase::Stopped).await;
        node.eventually("the memory is free", async || {
            fits(&node, &second).await.then_some(())
        })
        .await;
    });
}

#[test]
fn a_clock_that_is_set_back_gives_nobody_the_memory_of_another_vm() {
    let world = World::new();
    let (first, second) = roostd(async {
        let node = world.boot().await;
        let (first, create) = the_only_one(&node).await;
        world.clock.pass(HOUR);
        node.eventually("the memory is free", async || {
            fits(&node, &create).await.then_some(())
        })
        .await;
        // The reservation lapses.
        world.clock.pass(Millis(16_000));
        let created = node.begin(node.new_id(), create).await;
        node.finished(&created.operation).await;
        (first, id(&created.vm))
    });
    world.clock.go_back(HOUR);
    roostd(async {
        let node = world.boot().await;
        let start = async || start(&node, first).await;
        // A stop of a VM that is down does nothing, also not for its memory.
        node.power(first, PowerVerb::Stop).await;
        assert_eq!(start().await.unwrap_err().code, ProblemCode::NoCapacity);
        node.power(second, PowerVerb::Stop).await;
        let smaller = json!({ "memory": { "mib": 256 } });
        let smaller = node.patch(second, smaller, WriteOptions::default()).await;
        smaller.unwrap();
        start().await.unwrap();
        node.settled(first, VmPhase::Running).await;
    });
}

#[tokio::test]
async fn a_failed_change_takes_no_memory_from_another_vm() {
    let world = World::new();
    let node = world.boot().await;
    let (first, second) = the_only_one(&node).await;
    world.clock.pass(HOUR);
    node.eventually("the memory is free", async || {
        fits(&node, &second).await.then_some(())
    })
    .await;
    // The reservation lapses.
    world.clock.pass(Millis(16_000));
    let second = node.begin(node.new_id(), second).await;
    node.finished(&second.operation).await;
    let less = json!({ "memory": { "mib": 256 } });
    let mut change = less.clone();
    change["ttlSeconds"] = Value::Null;
    world.host.fake.refuse_next(is_apply, full());
    patch(&node, first, change).await.unwrap_err();
    let refused = start(&node, first).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    // Its owner is not stuck with it.
    let unprotected = json!({ "protected": false });
    patch(&node, first, unprotected).await.unwrap();

    node.power(id(&second.vm), PowerVerb::Stop).await;
    patch(&node, id(&second.vm), less).await.unwrap();
    start(&node, first).await.unwrap();
    node.settled(first, VmPhase::Running).await;
}

/// It has what it runs with, but not what it would start with.
#[tokio::test]
async fn a_failed_change_of_a_running_vm_takes_no_memory_from_another_vm() {
    let world = World::new();
    let node = world.boot().await;
    let (first, second) = the_only_one(&node).await;
    let much = second["spec"]["memory"].clone();
    let less = json!({ "memory": { "mib": 256 } });
    patch(&node, first, less.clone()).await.unwrap();
    node.power(first, PowerVerb::Restart).await;
    patch(&node, first, json!({ "memory": much }))
        .await
        .unwrap();

    let apply = world.host.hold_next(is_apply);
    let others = async {
        apply.reached.notified().await;
        let second = node.begin(node.new_id(), second).await;
        node.finished(&second.operation).await;
        world.host.fake.refuse_next(is_apply, full());
        apply.open.notify_one();
        id(&second.vm)
    };
    let (failed, second) = tokio::join!(patch(&node, first, less.clone()), others);
    failed.unwrap_err();
    let restart = async || {
        let permit = node.on("vm.restart", first).await;
        let options = PowerOptions::default();
        node.vms.power(&permit, PowerVerb::Restart, options).await
    };
    let refused = start(&node, first).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NoCapacity);
    assert_eq!(restart().await.unwrap_err().code, ProblemCode::NoCapacity);
    assert_eq!(node.vm(first).await.status.phase, VmPhase::Running);
    patch(&node, second, less).await.unwrap();
    node.power(second, PowerVerb::Restart).await;
    restart().await.unwrap();
}

/// A look at the VMs takes a while, and a VM may start and reach its end meanwhile.
#[tokio::test]
async fn a_vm_that_just_started_keeps_its_memory() {
    let world = World::new();
    let node = world.boot().await;
    let slow = json!({ "runStrategy": "manual", "memory": { "mib": 256 } });
    let slow = id(&node.create("slow", slow).await);
    node.power(slow, PowerVerb::Stop).await;
    let (vm, second) = the_only_one(&node).await;
    node.power(vm, PowerVerb::Stop).await;
    let asks_how_it_ended = move |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::ExitRecord { vm }) if *vm == slow);
    let look = world.host.hold_next(asks_how_it_ended);
    look.reached.notified().await;
    node.power(vm, PowerVerb::Start).await;
    world.clock.pass(HOUR);
    let asks_what_runs =
        |request: &HostRequest| matches!(request, HostRequest::Core(CoreRequest::UnitStates));
    let next_look = world.host.hold_next(asks_what_runs);
    look.open.notify_one();
    next_look.reached.notified().await;
    assert!(!fits(&node, &second).await);
    next_look.open.notify_one();
    node.settled(vm, VmPhase::Stopped).await;
}

#[tokio::test]
async fn a_vm_whose_time_is_over_says_how_to_keep_it() {
    let world = World::new();
    let node = world.boot().await;
    let spec = json!({ "ttlSeconds": 86400, "onExpire": "delete" });
    let vm = id(&node.create("web", spec).await);
    world.clock.pass(Millis(7_200_000));
    // Which is an hour after its creation.
    let default = json!({ "onExpire": "delete", "ttlSeconds": null });
    let refused = node.patch(vm, default, WriteOptions::default()).await;
    let field = refused.unwrap_err().fields.remove(0);
    assert_eq!(field.path, "deleteAfterSeconds");
    for way in ["--delete-after", "--persistent", "(a longer"] {
        assert!(field.message.contains(way), "{field:?}");
    }
    let stop = json!({ "ttlSeconds": null, "onExpire": "stop" });
    node.patch(vm, stop, WriteOptions::default()).await.unwrap();
}

#[test]
fn a_vm_without_a_record_is_left_alone() {
    let mut world = World::new();
    let vm = roostd(async {
        let node = world.boot().await;
        id(&node.create("web", json!({})).await)
    });
    world.forget_records();
    let before = world.host.fake.requests().len();
    roostd(async {
        let node = world.boot().await;
        world.host.looked().await;
        assert_eq!(node.vms.list(&node.admin()).await.unwrap(), []);
    });
    let requests = world.host.fake.requests();
    let touched = |request: &HostRequest| match request {
        HostRequest::Core(CoreRequest::Unit { vm: unit, .. }) => *unit == vm,
        _ => false,
    };
    assert!(!requests[before..].iter().any(touched));
}

/// A look at the VMs that began before a change must not act on what it saw.
#[tokio::test]
async fn a_vm_that_just_got_more_time_lives_on() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({ "ttlSeconds": 3600 })).await);
    let look = world.host.hold_a_look().await;
    world.clock.pass(Millis(3_601_000));
    let more = json!({ "ttlSeconds": 7200 });
    node.patch(vm, more, WriteOptions::default()).await.unwrap();
    look.open.notify_one();
    world.host.looked().await;
    let after = node.vm(vm).await;
    assert_eq!(after.status.phase, VmPhase::Running);
    assert_eq!(after.status.lock, None);
}

/// Waits until the VM runs, but not in the same run as before.
async fn again(node: &Node, before: &Vm) -> Vm {
    node.eventually("the VM runs again", async || {
        let now = node.vm(id(before)).await;
        let runs = now.status.phase == VmPhase::Running;
        (runs && now.status.incarnation != before.status.incarnation).then_some(now)
    })
    .await
}

#[tokio::test]
async fn trouble_with_one_vm_is_not_trouble_for_the_others() {
    let world = World::new();
    let node = world.boot().await;
    let mut vms = Vec::new();
    for called in ["damaged", "unreadable", "web"] {
        vms.push(node.create(called, json!({})).await);
    }
    let [damaged, unreadable, web] = &vms[..] else {
        unreachable!()
    };
    let record = |vm: &Vm| world.host.fake.paths().vm_record(&id(vm)).join("exit.bin");
    {
        let look = world.host.hold_a_look().await;
        for vm in &vms {
            world.host.fake.exit(&id(vm), 1).unwrap();
        }
        std::fs::write(record(damaged), "?").unwrap();
        std::fs::remove_file(record(unreadable)).unwrap();
        std::fs::create_dir(record(unreadable)).unwrap();
        look.open.notify_one();
    }
    let reason = |vm: &Vm| vm.status.last_stop.clone().unwrap().reason;
    assert_eq!(reason(&again(&node, web).await), StopReason::Crashed);
    assert_eq!(reason(&again(&node, damaged).await), StopReason::Unknown);

    let all = node.vms.list(&node.admin()).await.unwrap();
    let down = all.iter().find(|vm| id(vm) == id(unreadable)).unwrap();
    assert_ne!(down.status.phase, VmPhase::Running);
    let conditions = &down.status.conditions;
    assert!(
        conditions
            .iter()
            .any(|condition| condition.kind == "lastStop")
    );
    std::fs::remove_dir(record(unreadable)).unwrap();
    again(&node, unreadable).await;
}

#[tokio::test]
async fn an_operation_ends_even_if_nobody_can_tell_why_the_vm_stopped() {
    let world = World::new();
    let node = world.boot().await;
    let vm = node.create("web", json!({})).await;
    world.host.fake.refuse_next(
        |request| matches!(request, HostRequest::Core(CoreRequest::ExitRecord { .. })),
        HostRefusal::new(RefusalKind::Io, "the disk is broken"),
    );
    let after = node.power(id(&vm), PowerVerb::Restart).await;
    assert_ne!(after.status.incarnation, vm.status.incarnation);
    assert_eq!(after.status.lock, None);
}

fn is_new_account(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::AllocateUid { .. }))
}

fn is_apply(request: &HostRequest) -> bool {
    matches!(request, HostRequest::Core(CoreRequest::Apply { .. }))
}

fn full() -> HostRefusal {
    HostRefusal::new(RefusalKind::NoSpace, "the disk of the host is full")
}

impl World {
    /// The file of the only disk that a VM of this test has.
    fn disk(&self) -> PathBuf {
        let volumes = self.host.paths().volumes(&PoolId(name("default")));
        let mut files = volumes.read_dir().unwrap().map(|file| file.unwrap().path());
        let is_disk = |path: &PathBuf| {
            let record = std::fs::read_to_string(path.with_extension("toml"));
            path.extension().is_none() && record.is_ok_and(|text| text.contains("\"disk\""))
        };
        files.find(is_disk).unwrap()
    }
}

/// A VM with data on its disk, whose last change may have reached the host and then failed.
async fn with_a_doubtful_change(world: &World) -> VmId {
    let node = world.boot().await;
    let vm = id(&node.create("web", spec()).await);
    node.power(vm, PowerVerb::Stop).await;
    let disk = std::fs::OpenOptions::new().write(true).open(world.disk());
    disk.unwrap().write_all(b"precious").unwrap();

    let apply = world.host.hold_next(is_apply);
    let (vms, permit) = (node.vms.clone(), node.on("vm.patch", vm).await);
    let patch = PatchVm {
        switch_backend: None,
        labels: None,
        spec: Some(json!({ "memory": { "mib": 512 } })),
    };
    tokio::spawn(async move { vms.patch(&permit, patch, WriteOptions::default()).await });
    apply.reached.notified().await;
    vm
}

async fn remove(world: &World, node: &Node, vm: VmId) {
    let operation = delete(node, vm).await;
    assert_eq!(node.finished(&operation).await.error, None);
    assert_eq!(world.leftovers(), Vec::<String>::new());
}

fn has_its_data(world: &World) -> bool {
    std::fs::read(world.disk())
        .unwrap()
        .starts_with(b"precious")
}

#[test]
fn changes_that_fail_never_cost_a_vm_its_disk() {
    let world = World::new();
    let vm = roostd(with_a_doubtful_change(&world));
    world.host.fake.refuse_next(is_new_account, full());
    roostd(async {
        let node = world.boot().await;
        node.settled(vm, VmPhase::Stopped).await;
        // Now every volume of the VM counts as new for the next change, and that fails as well.
        world.host.fake.refuse_next(is_new_account, full());
        let start = begin_power(&node, vm, PowerVerb::Start).await;
        let start = node.finished(&start).await;
        assert_eq!(start.error.unwrap().code, ProblemCode::NoCapacity);
    });
    roostd(async {
        let node = world.boot().await;
        node.power(vm, PowerVerb::Start).await;
        assert!(has_its_data(&world));
        remove(&world, &node, vm).await;
    });
}

#[test]
fn a_change_goes_through_after_one_that_the_host_had_and_refused() {
    let world = World::new();
    let vm = roostd(async {
        let node = world.boot().await;
        let vm = id(&node.create("web", spec()).await);
        node.power(vm, PowerVerb::Stop).await;
        world.host.cut(Some(Cut {
            // The account, the disk and the seed come first.
            calls_before: 3,
            works: true,
        }));
        let (vms, permit) = (node.vms.clone(), node.on("vm.patch", vm).await);
        let patch = PatchVm {
            switch_backend: None,
            labels: None,
            spec: Some(json!({ "memory": { "mib": 512 } })),
        };
        tokio::spawn(async move { vms.patch(&permit, patch, WriteOptions::default()).await });
        world.host.hangs.notified().await;
        assert!(world.host.fake.requests().last().is_some_and(is_apply));
        vm
    });
    world.host.cut(None);
    world.host.fake.refuse_next(is_apply, full());
    roostd(async {
        let node = world.boot().await;
        node.settled(vm, VmPhase::Stopped).await;
        let more = json!({ "memory": { "mib": 768 } });
        node.patch(vm, more, WriteOptions::default()).await.unwrap();
        node.power(vm, PowerVerb::Restart).await;
        remove(&world, &node, vm).await;
    });
}

#[test]
fn a_vm_whose_launch_file_is_damaged_starts_with_its_data() {
    let world = World::new();
    roostd(async {
        let node = world.boot().await;
        let vm = id(&node.create("web", spec()).await);
        let file = world.host.paths().current(&vm).join("launch.bin");
        let disk = std::fs::OpenOptions::new().write(true).open(world.disk());
        disk.unwrap().write_all(b"precious").unwrap();

        std::fs::write(&file, "").unwrap();
        node.power(vm, PowerVerb::Restart).await;
        std::fs::remove_file(&file).unwrap();
        node.power(vm, PowerVerb::Stop).await;
        node.power(vm, PowerVerb::Start).await;
        assert!(has_its_data(&world));
        node.power(vm, PowerVerb::Restart).await;
        remove(&world, &node, vm).await;
    });
}

#[test]
fn a_damaged_record_keeps_no_other_vm_down() {
    let world = World::new();
    let [damaged, web] = roostd(async {
        let node = world.boot().await;
        let damaged = id(&node.create("damaged", spec()).await);
        let web = id(&node.create("web", spec()).await);
        node.power(web, PowerVerb::Stop).await;
        node.rewrite(damaged, |row| row["definition"] = json!("?"))
            .await;
        [damaged, web]
    });
    roostd(async {
        let node = world.boot().await;
        node.power(web, PowerVerb::Start).await;
        node.create("another", spec()).await;
        let vms = node.vms.list(&node.admin()).await.unwrap();
        let names: BTreeSet<_> = vms.iter().map(|vm| vm.metadata.name.as_str()).collect();
        assert_eq!(names, BTreeSet::from(["another", "web"]));

        // Whoever wants to remove what no VM uses has to know of it.
        for problem in [
            node.vms.records().await.unwrap_err(),
            (node.vms.target(&VmRef::Id(damaged), &name("default")).await).unwrap_err(),
        ] {
            assert_eq!(problem.code, ProblemCode::Internal);
            assert!(problem.detail.contains(&damaged.to_string()), "{problem}");
        }
    });
}

/// An earlier roostd may have written down that the disks of a VM are to go.
#[test]
fn a_volume_in_use_is_never_dropped() {
    let world = World::new();
    roostd(async {
        let node = world.boot().await;
        let vm = id(&node.create("web", spec()).await);
        let disk = std::fs::OpenOptions::new().write(true).open(world.disk());
        disk.unwrap().write_all(b"precious").unwrap();
        for verb in [PowerVerb::Restart, PowerVerb::Start] {
            node.power(vm, PowerVerb::Stop).await;
            node.rewrite(vm, |row| {
                let disk = row["definition"]["disks"]["data"]["volume"].clone();
                row["drop"] = json!([{ "id": disk, "keep": false }]);
            })
            .await;
            node.power(vm, verb).await;
            assert!(has_its_data(&world), "{verb:?}");
        }
        node.power(vm, PowerVerb::Stop).await;
        let less = json!({ "memory": { "mib": 512 } });
        node.patch(vm, less, WriteOptions::default()).await.unwrap();
        assert!(has_its_data(&world));
    });
}

/// Leaves a VM with an operation that nobody drives, as if its end could not be written down.
async fn strand(node: &Node, vm: VmId) -> OperationId {
    let start = begin_power(node, vm, PowerVerb::Start).await;
    node.finished(&start).await;
    let unfinished = |row: &mut Value| {
        row["journal"] = json!([]);
        row["operation"]["state"] = json!("running");
        row["operation"]["steps"] = json!([]);
        row["operation"]["finishedAt"] = json!(null);
    };
    let stranded = node.repeat(start.id, 1, unfinished).await[0];
    let lock = json!({ "operation": stranded, "since": 1, "reason": "start" });
    node.rewrite(vm, move |row| row["lock"] = lock).await;
    stranded
}

#[tokio::test]
async fn an_operation_that_nobody_drives_is_picked_up() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let stranded = strand(&node, vm).await;
    node.settled(vm, VmPhase::Running).await;
    let all = node.vms.operations(&node.admin()).await.unwrap();
    let ended = all.iter().find(|operation| operation.id == stranded);
    assert_eq!(ended.unwrap().state, OpState::Succeeded);
}

#[tokio::test]
async fn an_unlock_gives_up_an_operation_that_nobody_drives() {
    let world = World::new();
    let node = world.boot().await;
    let vm = id(&node.create("web", json!({})).await);
    let look = world.host.hold_a_look().await;
    let stranded = strand(&node, vm).await;
    let permit = node.on("vm.unlock", vm).await;
    world.clock.pass(Millis(60_000));
    let asked = world.clock.now();
    let unlocked = node.vms.unlock(&permit).await.unwrap();
    assert_eq!(unlocked.status.lock, None);
    look.open.notify_one();
    let seen = async || node.vm(vm).await.status.idle;
    let idle = node.eventually("the node saw the VM", seen).await;
    assert!(idle.last_use.unwrap().at >= asked, "it is a use");
    let all = node.vms.operations(&node.admin()).await.unwrap();
    let ended = all.iter().find(|operation| operation.id == stranded);
    let error = ended.unwrap().error.clone().unwrap();
    assert_eq!(error.code, ProblemCode::Conflict);
    node.power(vm, PowerVerb::Stop).await;
}

#[tokio::test]
async fn a_start_that_is_refused_is_not_tried_all_the_time() {
    let world = World::new();
    let node = world.boot().await;
    let other = id(&node.create("other", json!({})).await);
    let port = {
        let anyone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        anyone.local_addr().unwrap().port()
    };
    let forwards = json!({ "web": { "guestPort": 80, "hostPort": port } });
    let spec = json!({ "nics": { "lan": { "forwards": forwards } } });
    let vm = node.create("web", spec).await;
    let stranger = node.occupy((Ipv4Addr::LOCALHOST, port)).await;
    world.host.fake.exit(&id(&vm), 1).unwrap();
    let failure = node
        .eventually("the VM says why it is down", async || {
            failed_start(&node.vm(id(&vm)).await)
        })
        .await;
    assert!(!failure.ok);
    assert!(failure.message.contains(&port.to_string()), "{failure:?}");

    let tries = async || {
        let audit = node.audit().await;
        audit.iter().filter(|entry| entry.op == "vm.start").count()
    };
    let before = tries().await;
    // The node looks at all VMs whenever one of them changes.
    for ttl in 1_000..1_020 {
        let change = json!({ "ttlSeconds": ttl });
        let changed = node.patch(other, change, WriteOptions::default()).await;
        changed.unwrap();
        world.clock.pass(Millis(100));
    }
    world.host.looked().await;
    let more = tries().await - before;
    assert!(more < 5, "{more} more tries in a few seconds");

    drop(stranger);
    world.clock.pass(Millis(300_000));
    again(&node, &vm).await;
    let after = node.settled(id(&vm), VmPhase::Running).await;
    assert_eq!(failed_start(&after), None);
}

fn failed_start(vm: &Vm) -> Option<Condition> {
    let mut conditions = vm.status.conditions.iter();
    let failure = conditions.find(|condition| condition.kind == "start");
    failure.cloned()
}

async fn portable(node: &Node) -> VmId {
    pinned_to_vz(node, "portable", json!({"source":"blank","size":1})).await
}

async fn pinned_to_vz(node: &Node, name: &str, root: Value) -> VmId {
    let spec = json!({
        "runStrategy": "manual",
        "nics": {},
        "agent": {"install":"off"},
        "disks": {"root":root}
    });
    let vm = id(&node.create(name, spec).await);
    // The simulated host has only one backend. Its on-disk guest can still
    // stand in for one pinned to a backend disabled before the daemon restarted.
    node.rewrite(vm, |row| row["definition"]["abi"]["backend"] = json!("vz"))
        .await;
    vm
}

async fn switch_request(node: &Node, vm: VmId) -> (Permit, PatchVm, WriteOptions) {
    let permit = node
        .on_with(
            "vm.patch",
            vm,
            &[Privilege::VmPower, Privilege::VmCredentials],
        )
        .await;
    let patch = PatchVm {
        switch_backend: Some(roost_api::SwitchBackend {
            to: "fake".parse().unwrap(),
            reset_efi: true,
        }),
        ..PatchVm::default()
    };
    let options = WriteOptions {
        if_match: Some(node.vm(vm).await.metadata.resource_version),
        ..WriteOptions::default()
    };
    (permit, patch, options)
}

/// With these rights on the VM, and the one to make it on the other node.
async fn to_move(node: &Node, vm: VmId, to: NodeId, on_vm: &[Privilege]) -> Permit {
    let known = VmRef::Id(vm);
    let target = node.vms.target(&known, &name("default")).await.unwrap();
    let there = Target::new_vm(target.project.clone().unwrap(), to);
    let on_vm = on_vm.iter().map(|privilege| (*privilege, target.clone()));
    let uses: Vec<_> = on_vm.chain([(Privilege::VmCreate, there)]).collect();
    let roster = node.deps.late.fleet().unwrap().roster();
    let context = roster.auth(node.me(), node.deps.clock.now());
    node.permit_for(&context, &node.admin(), "vm.move", &target, &uses, None)
}

#[tokio::test]
async fn the_permit_to_give_a_move_up_begins_none() {
    let world = World::arm64();
    let node = world.boot().await;
    let vm = portable(&node).await;
    let seen = node.vm(vm).await.metadata.resource_version;
    let source = node.vms.source().unwrap();
    let [here, there] = [7, 8].map(|n| NodeId::from_digest(&key(n).public().digest()));
    let on_vm = &[Privilege::VmPower];
    let to_give_up = node.on_with("vm.move", vm, on_vm).await;
    let elsewhere = to_move(&node, vm, there, on_vm).await;
    for permit in [to_give_up, elsewhere] {
        let problem = source.inspect(&permit, here, &seen, None).await;
        let problem = problem.err().unwrap();
        let detail = "the permit for vm.move does not include vm.create";
        assert_eq!(problem.detail, detail);
    }
    let permit = to_move(&node, vm, here, on_vm).await;
    source.inspect(&permit, here, &seen, None).await.unwrap();
}

#[tokio::test]
async fn a_portable_move_omits_the_efi_store_only_with_credential_access() {
    let world = World::arm64();
    let node = world.boot().await;
    let vm = portable(&node).await;
    let before = node.definition(vm).await;
    let seen = node.vm(vm).await.metadata.resource_version;
    let target = NodeId::from_digest(&key(7).public().digest());
    let source = node.vms.source().unwrap();
    let permit = to_move(&node, vm, target, &[Privilege::VmPower]).await;
    let switch = Some(roost_api::SwitchBackend {
        to: "fake".parse().unwrap(),
        reset_efi: true,
    });
    assert!(
        source
            .inspect(&permit, target, &seen, switch.clone())
            .await
            .is_err()
    );
    let strict = source.inspect(&permit, target, &seen, None).await.unwrap();
    assert!(strict.volumes.fresh_efi_for.is_none());
    let on_vm = [Privilege::VmPower, Privilege::VmCredentials];
    let permit = to_move(&node, vm, target, &on_vm).await;
    let outgoing = source
        .inspect(&permit, target, &seen, switch.clone())
        .await
        .unwrap();
    assert!(outgoing.blockers.is_empty(), "{:?}", outgoing.blockers);
    assert_eq!(
        outgoing.volumes.fresh_efi_for.as_ref().unwrap().as_str(),
        "fake"
    );
    assert_eq!(outgoing.plan.switch_backend, switch);
    assert_eq!(outgoing.volumes.disks, strict.volumes.disks);
    assert_eq!(node.definition(vm).await, before);
}

#[tokio::test]
async fn a_switch_replaces_only_the_firmware_store_and_launch_after_confirmation() {
    let world = World::arm64();
    let node = world.boot().await;
    let vm = portable(&node).await;
    let before = node.definition(vm).await;
    let old_files = world.leftovers().len();
    let (permit, patch, options) = switch_request(&node, vm).await;
    let try_switch = async |request, options| node.vms.patch(&permit, request, options).await;
    let mut preview = patch.clone();
    preview.switch_backend.as_mut().unwrap().reset_efi = false;
    let plan = try_switch(
        preview.clone(),
        WriteOptions {
            dry_run: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(plan.changed);
    assert_eq!(plan.object.status.abi.unwrap().backend, "fake");
    assert!(try_switch(preview, options.clone()).await.is_err());
    let stale = WriteOptions {
        if_match: Some("0".into()),
        ..Default::default()
    };
    assert!(try_switch(patch.clone(), stale).await.is_err());
    assert!(
        try_switch(patch.clone(), WriteOptions::default())
            .await
            .is_err()
    );
    let mut unavailable = patch.clone();
    unavailable.switch_backend.as_mut().unwrap().to = "qemu".parse().unwrap();
    let problem = try_switch(unavailable, options.clone()).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Unsupported);
    let mut mixed = patch.clone();
    mixed.spec = Some(json!({"protected": false}));
    assert!(try_switch(mixed, options.clone()).await.is_err());
    let denied = node.on("vm.patch", vm).await;
    assert!(
        node.vms
            .patch(&denied, patch.clone(), options.clone())
            .await
            .is_err()
    );
    assert_eq!(before, node.definition(vm).await);
    assert_eq!(old_files, world.leftovers().len());

    let done = try_switch(patch, options).await.unwrap();
    assert!(done.changed);
    assert_eq!(done.object.status.desired_power, DesiredPower::Stopped);
    let after = node.definition(vm).await;
    for key in ["identity", "has", "disks", "forwards", "seed", "agent"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    assert_ne!(after["nvram"], before["nvram"]);
    assert_eq!(after["abi"]["backend"], "fake");
    assert_eq!(after["spec"]["placement"]["require"]["backend"], "fake");
    assert_eq!(old_files, world.leftovers().len());
    let (_, patch, options) = switch_request(&node, vm).await;
    assert!(!try_switch(patch.clone(), options).await.unwrap().changed);
    assert_eq!(after, node.definition(vm).await);
    node.power(vm, PowerVerb::Start).await;
    let (_, _, options) = switch_request(&node, vm).await;
    let problem = try_switch(patch, options).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Conflict);
}

#[tokio::test]
async fn a_failed_switch_restores_the_original_firmware_and_pin() {
    let world = World::arm64();
    let node = world.boot().await;
    let vm = portable(&node).await;
    let before = node.definition(vm).await;
    let files = world.leftovers().len();
    world.host.fake.refuse_next(
        |request| matches!(request, HostRequest::Core(CoreRequest::Apply { .. })),
        HostRefusal::new(RefusalKind::NoSpace, "the disk is full"),
    );
    let (permit, patch, options) = switch_request(&node, vm).await;
    let refused = node.vms.patch(&permit, patch, options).await.unwrap_err();
    assert!(refused.detail.contains("disk is full"), "{refused:?}");
    assert_eq!(before, node.definition(vm).await);
    assert_eq!(files, world.leftovers().len());
}

#[test]
fn a_switch_survives_an_interruption_at_each_host_write() {
    let kills = killed_everywhere(
        World::arm64,
        async |_, node| portable(node).await,
        async |node, vm| {
            let (permit, patch, options) = switch_request(node, vm).await;
            let vms = node.vms.clone();
            begun_by(node, async move {
                let _ = vms.patch(&permit, patch, options).await;
            })
            .await
        },
        async |world, node, vm| {
            let stopped = node.settled(vm, VmPhase::Stopped).await;
            assert_eq!(stopped.status.abi.unwrap().backend, "fake");
            node.power(vm, PowerVerb::Start).await;
            all_is_well(world, node, vm).await;
        },
    );
    assert!(kills >= 3, "{kills}");
}

#[tokio::test]
async fn a_vm_that_cannot_switch_keeps_its_pin_and_hears_every_reason() {
    let world = World::arm64();
    let node = world.boot().await;
    let spec = json!({"runStrategy":"manual", "cpu":{"model":"Fake-v1"}});
    let vm = id(&node.create("old", spec).await);
    let before = node.definition(vm).await;
    let (permit, mut patch, options) = switch_request(&node, vm).await;
    patch.switch_backend.as_mut().unwrap().to = "vz".parse().unwrap();
    let blocked = node.vms.patch(&permit, patch, options).await.unwrap_err();
    let paths: Vec<_> = blocked.fields.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["disks", "cpu.model"], "{blocked:?}");
    assert_eq!(before, node.definition(vm).await);
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn only_an_independent_image_disk_switches_to_a_backend_without_overlays() {
    let world = World::arm64();
    let node = world.boot().await;
    let digest = world.storage.add_raw_image("arm");
    let image = json!({"source":{"image":format!("sha256:{digest}")}});
    let overlay = pinned_to_vz(&node, "overlay", image.clone()).await;
    drop(node);

    world.host.lack([roost_caps::Cap::DiskOverlay]);
    let node = world.boot().await;
    let before = node.definition(overlay).await;
    assert!(!before["disks"]["root"]["base"].is_null());
    let (permit, patch, options) = switch_request(&node, overlay).await;
    let refused = node.vms.patch(&permit, patch, options).await.unwrap_err();
    let mut fields = refused.fields.iter();
    assert!(fields.any(|e| e.path == "disks.root.source"), "{refused:?}");
    assert_eq!(before, node.definition(overlay).await);

    let raw = pinned_to_vz(&node, "raw", image).await;
    let before = node.definition(raw).await;
    assert!(before["disks"]["root"]["base"].is_null());
    let (permit, patch, options) = switch_request(&node, raw).await;
    node.vms.patch(&permit, patch, options).await.unwrap();
    let after = node.definition(raw).await;
    assert_eq!(after["abi"]["backend"], "fake");
    assert_eq!(after["disks"], before["disks"]);
}

#[tokio::test]
async fn a_switch_retries_when_the_host_reports_failure_after_publication() {
    let world = World::arm64();
    let node = world.boot().await;
    let vm = portable(&node).await;
    let before = node.definition(vm).await;
    let files = world.leftovers().len();
    world
        .host
        .fail_after_publish
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (permit, patch, options) = switch_request(&node, vm).await;
    node.vms.patch(&permit, patch, options).await.unwrap();
    node.settled(vm, VmPhase::Stopped).await;
    let after = node.definition(vm).await;
    assert_ne!(before["nvram"], after["nvram"]);
    assert_eq!(after["abi"]["backend"], "fake");
    assert_eq!(world.leftovers().len(), files);
    node.power(vm, PowerVerb::Start).await;
}
