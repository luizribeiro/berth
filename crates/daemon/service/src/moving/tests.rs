use std::{path::PathBuf, sync::Arc};

use berth_auth::{Creator, OwnerChain, Signer as _};
use berth_store::Store;
use berth_types::{ObjectId, UniqueName};

use super::*;
use crate::{
    FleetService as _, SystemClock,
    testing::{TestFleet, key},
};

const NOW: UnixMillis = UnixMillis(2_000_000);

fn operation(n: u8) -> OperationId {
    OperationId::new(NOW, [n; 10])
}

fn id(n: u8) -> ReservationId {
    ReservationId::new(NOW, [n; 10])
}

fn content() -> Blake3 {
    Blake3::of(b"definition, disks and firmware")
}

fn hash() -> Blake3 {
    Blake3::of(b"target spec")
}

struct Site {
    node: NodeIdentity,
    roster: Arc<Roster>,
    path: PathBuf,
}

impl Site {
    // Every call must work with only what survived the previous process.
    async fn run<R: Send + 'static>(
        &self,
        apply: impl FnOnce(Moves<'_>, &mut Tx<'_>) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        let node = self.node.clone();
        let roster = self.roster.clone();
        let store = Store::open(&self.path)?;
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
    }

    async fn release(&self, vm: VmId, op: OperationId) {
        let pending = self
            .run(move |_, tx| pending_release(tx, vm))
            .await
            .unwrap();
        assert_eq!(pending, Some(op));
        assert!(
            self.run(move |_, tx| released(tx, vm, operation(77)))
                .await
                .is_err()
        );
        for _ in 0..2 {
            self.run(move |_, tx| released(tx, vm, op)).await.unwrap();
        }
    }

    async fn phase(&self, operation: OperationId) -> Phase {
        self.run(move |_, tx| lookup(tx, operation))
            .await
            .unwrap()
            .unwrap()
            .1
    }

    async fn allowed(&self, record: &Signed<VmRecord>) -> bool {
        let record = record.clone();
        self.run(move |moves, tx| moves.may_start(tx, &record))
            .await
            .is_ok()
    }

    async fn begin(&self, plan: &Move) -> Result<()> {
        let plan = plan.clone();
        self.run(move |moves, tx| moves.begin(tx, plan)).await
    }

    async fn reserve(&self, plan: &Move, reservation: ReservationId) -> Result<()> {
        let plan = plan.clone();
        self.run(move |moves, tx| moves.reserve(tx, plan, reservation))
            .await
    }

    async fn ready(&self, plan: &Move, reservation: ReservationId) -> Signed<Ready> {
        let op = plan.operation;
        self.reserve(plan, reservation).await.unwrap();
        self.run(move |moves, tx| moves.verified(tx, op, reservation, content(), hash()))
            .await
            .unwrap();
        let Phase::Verified(ready) = self.phase(op).await else {
            panic!()
        };
        ready
    }

    async fn give(
        &self,
        op: OperationId,
        ready: &Signed<Ready>,
        now: UnixMillis,
    ) -> Result<Signed<HandOver>> {
        let ready = ready.clone();
        self.run(move |moves, tx| moves.surrender(tx, op, content(), ready, now))
            .await?;
        let Phase::Surrendered { step, .. } = self.phase(op).await else {
            panic!()
        };
        Ok(step)
    }

    async fn activate(
        &self,
        op: OperationId,
        step: &Signed<HandOver>,
    ) -> Result<Option<Signed<VmRecord>>> {
        let step = step.clone();
        self.run(move |moves, tx| moves.activate(tx, op, step))
            .await
    }

    async fn cancel(&self, op: OperationId) -> Result<Signed<Cancellation>> {
        self.run(move |moves, tx| moves.cancel(tx, op)).await?;
        let Phase::Cancelled(cancelled) = self.phase(op).await else {
            panic!()
        };
        Ok(cancelled)
    }

    async fn discard(&self, plan: &Move, cancelled: &Signed<Cancellation>) -> Result<()> {
        let plan = plan.clone();
        let cancelled = cancelled.clone();
        self.run(move |moves, tx| moves.discard(tx, plan, &cancelled))
            .await
    }
}

fn sites() -> (tempfile::TempDir, Site, Site, Move) {
    let dir = tempfile::tempdir().unwrap();
    let node = |n, name: &str| NodeIdentity {
        id: NodeId::from_digest(&key(n).public().digest()),
        name: name.parse().unwrap(),
        signer: Arc::new(key(n)),
        transport_key: [n; 32],
    };
    let home = node(1, "home");
    let fleet = TestFleet::with_node(home.clone(), Arc::new(SystemClock::default()));
    let attic = node(2, "attic");
    fleet.add_node("attic", 2);
    let site = |node: NodeIdentity| Site {
        path: dir.path().join(node.name.as_str()),
        roster: fleet.roster(),
        node,
    };
    let vm = VmId::new(NOW, [1; 10]);
    let record = VmRecord {
        fleet: fleet.roster().fleet_id(),
        vm,
        node: home.id,
        epoch: Epoch(1),
        name: "db".parse().unwrap(),
        project: UniqueName {
            name: "default".parse().unwrap(),
            id: ObjectId::new([1; 16]),
        },
        chain: OwnerChain::new(
            Creator::LocalAdmin {
                node: home.id,
                uid: 0,
            },
            vm,
            home.id,
        ),
        spec_hash: Blake3::of(b"source spec"),
        reservation: id(1),
        at: NOW,
        hand_overs: Vec::new(),
    };
    let plan = Move {
        switch_backend: None,
        operation: operation(1),
        vm,
        from: home.id,
        to: attic.id,
        source: Signed::sign(&record, &*home.signer).unwrap(),
    };
    let (home, attic) = (site(home), site(attic));
    (dir, home, attic, plan)
}

#[tokio::test]
async fn a_portable_move_cannot_resume_with_a_different_backend() {
    let (_dir, home, attic, strict) = sites();
    let old = serde_json::to_value(&strict).unwrap();
    assert!(old.get("switch_backend").is_none());
    assert_eq!(serde_json::from_value::<Move>(old).unwrap(), strict);
    let mut plan = strict.clone();
    plan.switch_backend = Some(berth_api::SwitchBackend {
        to: "vz".parse().unwrap(),
        reset_efi: false,
    });
    assert!(home.begin(&plan).await.is_err());
    assert!(attic.reserve(&plan, id(2)).await.is_err());
    plan.switch_backend.as_mut().unwrap().reset_efi = true;
    for _ in 0..2 {
        home.begin(&plan).await.unwrap();
        attic.reserve(&plan, id(2)).await.unwrap();
    }
    assert!(home.begin(&strict).await.is_err());
    assert!(attic.reserve(&strict, id(2)).await.is_err());
    plan.switch_backend.as_mut().unwrap().to = "qemu".parse().unwrap();
    assert!(home.begin(&plan).await.is_err());
    assert!(attic.reserve(&plan, id(2)).await.is_err());
}

#[tokio::test]
async fn a_move_survives_a_restart_at_every_step_and_lost_replies() {
    let (_dir, home, attic, plan) = sites();
    let (op, vm) = (plan.operation, plan.vm);
    assert!(home.allowed(&plan.source).await);
    assert!(attic.begin(&plan).await.is_err());
    home.begin(&plan).await.unwrap();
    home.begin(&plan).await.unwrap();
    assert!(!home.allowed(&plan.source).await);
    let competing = Move {
        operation: operation(2),
        ..plan.clone()
    };
    assert!(home.begin(&competing).await.is_err());
    attic.reserve(&plan, id(2)).await.unwrap();
    assert!(attic.reserve(&competing, id(3)).await.is_err());
    assert!(attic.reserve(&plan, id(3)).await.is_err());
    let wrong = attic
        .run(move |moves, tx| moves.verified(tx, op, id(3), content(), hash()))
        .await;
    assert!(wrong.is_err());
    let ready = attic.ready(&plan, id(2)).await;
    assert!(home.give(op, &ready, NOW).await.is_err());
    assert!(
        home.run(move |moves, tx| moves.blocked(tx, vm, operation(2)))
            .await
            .is_err()
    );
    for _ in 0..2 {
        home.run(move |moves, tx| moves.blocked(tx, vm, op))
            .await
            .unwrap();
        attic
            .run(move |moves, tx| moves.verified(tx, op, id(2), content(), hash()))
            .await
            .unwrap();
    }
    let other = ready.clone();
    let wrong = home
        .run(move |moves, tx| moves.surrender(tx, op, hash(), other, NOW))
        .await;
    assert!(wrong.is_err());
    let fake = Signed::sign(&*ready.verify(ready.claimed_key()).unwrap(), &key(1)).unwrap();
    assert!(home.give(op, &fake, NOW).await.is_err());
    let saved = ready.clone();
    let failed = home
        .run(move |moves, tx| {
            moves.surrender(tx, op, content(), saved, NOW)?;
            Err::<(), _>(StoreError::Stale)
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(home.phase(op).await, Phase::Blocked);
    let step = home.give(op, &ready, NOW).await.unwrap();
    assert_eq!(home.give(op, &ready, UnixMillis(9)).await.unwrap(), step);
    assert!(home.cancel(op).await.is_err());
    assert!(!home.allowed(&plan.source).await);
    let other = MoveReservation {
        id: id(3),
        to: plan.to,
        from: plan.from,
        vm,
        content: content(),
    };
    let other = other.hand_over(&home.roster, &plan.source, NOW).unwrap();
    let other = Signed::sign(&other, &key(1)).unwrap();
    assert!(attic.activate(op, &other).await.is_err());
    let saved = step.clone();
    let failed = attic
        .run(move |moves, tx| {
            moves.activate(tx, op, saved)?;
            Err::<(), _>(StoreError::Stale)
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(attic.phase(op).await, Phase::Verified(ready));
    let active = attic.activate(op, &step).await.unwrap().unwrap();
    assert!(attic.allowed(&active).await);
    assert!(!home.allowed(&plan.source).await);
    assert_eq!(attic.activate(op, &step).await.unwrap(), None);
    assert!(attic.activate(op, &other).await.is_err());
    let mut changed = own_record(&*attic.roster, &active).unwrap();
    changed.spec_hash = Blake3::of(b"after reconfiguration");
    let changed = Signed::sign(&changed, &key(2)).unwrap();
    assert!(attic.allowed(&changed).await);
    assert!(
        home.run(move |moves, tx| moves.confirm(tx, op, &changed, NOW))
            .await
            .is_err()
    );
    for now in [NOW, UnixMillis(9)] {
        let Phase::Active { receipt, .. } = attic.phase(op).await else {
            panic!()
        };
        assert_eq!(receipt, active);
        home.run(move |moves, tx| moves.confirm(tx, op, &receipt, now))
            .await
            .unwrap();
    }
    let Phase::Surrendered { confirmed, .. } = home.phase(op).await else {
        panic!()
    };
    assert_eq!(confirmed, Some(NOW));
}

#[tokio::test]
async fn cancellation_is_the_sources_decision_and_can_overtake_the_reservation() {
    let (_dir, home, attic, plan) = sites();
    let (op, vm) = (plan.operation, plan.vm);
    home.begin(&plan).await.unwrap();
    home.run(move |moves, tx| moves.blocked(tx, vm, op))
        .await
        .unwrap();
    let ready = attic.ready(&plan, id(2)).await;
    assert!(attic.cancel(op).await.is_err());
    let wrong = Signed::sign(&plan.cancellation(), &key(2)).unwrap();
    assert!(attic.discard(&plan, &wrong).await.is_err());
    let cancelled = home.cancel(op).await.unwrap();
    assert_eq!(home.cancel(op).await.unwrap(), cancelled);
    assert!(!home.allowed(&plan.source).await);
    home.release(vm, op).await;
    assert!(home.allowed(&plan.source).await);
    assert!(home.give(op, &ready, NOW).await.is_err());
    attic.discard(&plan, &cancelled).await.unwrap();
    attic.discard(&plan, &cancelled).await.unwrap();
    assert!(attic.reserve(&plan, id(2)).await.is_err());
    assert!(home.begin(&plan).await.is_err());
    let next = Move {
        operation: operation(2),
        ..plan.clone()
    };
    home.begin(&next).await.unwrap();
    assert!(attic.reserve(&next, id(2)).await.is_err());
    assert!(attic.discard(&next, &cancelled).await.is_err());
    let stopped = home.cancel(next.operation).await.unwrap();
    home.release(vm, next.operation).await;
    attic.discard(&next, &stopped).await.unwrap();
    assert!(attic.reserve(&next, id(3)).await.is_err());
    assert!(home.allowed(&plan.source).await);
}

#[tokio::test]
async fn returning_to_a_previous_owner_does_not_reactivate_an_earlier_copy() {
    let (_dir, home, attic, plan) = sites();
    let (op, vm) = (plan.operation, plan.vm);
    home.begin(&plan).await.unwrap();
    home.run(move |moves, tx| moves.blocked(tx, vm, op))
        .await
        .unwrap();
    let ready = attic.ready(&plan, id(2)).await;
    let step = home.give(op, &ready, NOW).await.unwrap();
    let receipt = attic.activate(op, &step).await.unwrap().unwrap();
    let mut back = Move {
        switch_backend: None,
        operation: operation(2),
        vm,
        from: plan.to,
        to: plan.from,
        source: receipt.clone(),
    };
    assert!(home.reserve(&back, id(3)).await.is_err());
    home.run(move |moves, tx| moves.confirm(tx, op, &receipt, NOW))
        .await
        .unwrap();
    let mut wrong = own_record(&*attic.roster, &back.source).unwrap();
    wrong.hand_overs.clear();
    let wrong = Move {
        source: Signed::sign(&wrong, &key(2)).unwrap(),
        ..back.clone()
    };
    assert!(home.reserve(&wrong, id(3)).await.is_err());
    attic.begin(&back).await.unwrap();
    home.reserve(&back, id(3)).await.unwrap();
    let cancel = attic.cancel(back.operation).await.unwrap();
    home.discard(&back, &cancel).await.unwrap();
    attic.release(vm, back.operation).await;
    assert!(attic.allowed(&back.source).await);
    assert!(!home.allowed(&plan.source).await);
    let next = operation(3);
    back.operation = next;
    attic.begin(&back).await.unwrap();
    attic
        .run(move |moves, tx| moves.blocked(tx, vm, next))
        .await
        .unwrap();
    let ready = home.ready(&back, id(4)).await;
    let returned = attic.give(next, &ready, NOW).await.unwrap();
    assert!(attic.activate(op, &step).await.is_err());
    assert!(!attic.allowed(&back.source).await);
    let active = home.activate(next, &returned).await.unwrap().unwrap();
    assert!(!home.allowed(&active).await);
    home.release(vm, op).await;
    assert!(home.allowed(&active).await);
    assert!(!home.allowed(&plan.source).await);
    assert!(
        home.begin(&Move {
            operation: operation(4),
            ..plan
        })
        .await
        .is_err()
    );
    let Phase::Active { receipt, .. } = attic.phase(op).await else {
        panic!()
    };
    assert_eq!(receipt, back.source);
}
