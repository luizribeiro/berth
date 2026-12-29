use std::{
    future::pending,
    sync::{Arc, Weak},
    time::Duration,
};

use async_trait::async_trait;
use roost_api::{
    AuditRecord, Event, EventAction, Kind, LeaseReply, LeaseRequest, Operation, PeerKind, Problem,
    ProblemCode, Quota, SelfInfo, SelfMetadata, SettleRequest, UnleaseRequest, Verdict, ops,
};
use roost_auth::{
    Demand, Lease, Permit, PolicyKind, Principal, ScopePath, Signed, Usage, WorkloadId,
};
use roost_fleet_core::VmRecord;
use roost_service::{Clock, GuestRefusals, NodeIdentity, WorkloadService};
use roost_store::{Expect, NewEvent, Record, Store, StoreError};
use roost_transport::{BoxIo, Incoming, PeerIdentity};
use roost_types::{Incarnation, Name, NodeId, VmId};
use roost_vmm_proto::{GuestRefusal, GuestRefused};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{
        broadcast::{self, error::RecvError},
        mpsc,
    },
    time::{Instant, MissedTickBehavior, interval, sleep},
};

use crate::{
    around::Around,
    children::{Children, is_transient},
    guests::{Found, Guests, Reach, guest_of, kept, reach, tether},
    home::{Wish, internal, verified},
    ledger::Ledger,
    peers::Peers,
};

/// How often the open connections of a guest look for a change that no event announced, such as a
/// grant that expired.
const RECHECK: Duration = Duration::from_secs(1);

const TICK: Duration = Duration::from_secs(5);
const TICKS_PER_SWEEP: u64 = 6;
const TICKS_PER_FULL_SWEEP: u64 = 720;

pub struct Workload {
    pub(crate) node: NodeIdentity,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) around: Arc<dyn Around>,
    pub(crate) ledger: Ledger,
    pub(crate) children: Children,
    pub(crate) peers: Peers,
    store: Store,
    guests: Guests,
    incoming: mpsc::Sender<Incoming>,
}

/// The run of a VM that last said it is ready.
#[derive(Serialize, Deserialize)]
pub struct Ready {
    vm: VmId,
    incarnation: Incarnation,
}

impl Record for Ready {
    const KIND: &'static str = "guest-ready";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.vm.to_string()
    }
}

impl Workload {
    pub fn new(
        node: NodeIdentity,
        clock: Arc<dyn Clock>,
        store: Store,
        around: Arc<dyn Around>,
        incoming: mpsc::Sender<Incoming>,
    ) -> Self {
        Self {
            ledger: Ledger::new(node.id, store.clone()),
            children: Children::new(store.clone()),
            peers: Peers::new(node.signer.clone()),
            guests: Guests::default(),
            node,
            clock,
            around,
            store,
            incoming,
        }
    }

    /// Answers the node of a guest, which vouches for who the guest is.
    pub async fn answer_lease(
        &self,
        who: &WorkloadId,
        request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        let id = <[u8; 16]>::try_from(request.request.as_bytes()).map_err(|_| {
            Problem::new(ProblemCode::Invalid, "the id of the request has 16 bytes")
        })?;
        let wish = Wish {
            who,
            grant: request.grant.as_ref(),
            demand: &request.demand,
        };
        let roster = self.around.roster()?;
        let lease = self.lend(&roster, id, wish, PeerKind::Fleet).await?;
        Ok(LeaseReply { lease })
    }

    /// Who speaks for this run of the VM, if it is the current one.
    async fn guest(&self, vm: VmId, incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        let ended = || Problem::new(ProblemCode::Unauthenticated, "this run of the VM has ended");
        let target = self.around.vm(vm).await.map_err(|problem| {
            if problem.code == ProblemCode::NotFound {
                ended()
            } else {
                problem
            }
        })?;
        guest_of(target, self.node.id)
            .filter(|who| (who.vm, who.incarnation) == (vm, incarnation))
            .ok_or_else(ended)
    }

    /// What the guest may do, as this or another of its connections found out after `since`.
    async fn standing(
        &self,
        vm: VmId,
        incarnation: Incarnation,
        since: Instant,
    ) -> Result<Arc<Reach>, Problem> {
        let found = self.guests.found(vm);
        let mut found = found.lock().await;
        if let Some(last) = &*found
            && last.at >= since
            && last.who.incarnation == incarnation
        {
            return Ok(last.reach.clone());
        }
        let at = Instant::now();
        let who = self.guest(vm, incarnation).await?;
        let roster = self.around.roster()?;
        let reach = Arc::new(reach(&roster.auth(self.node.id, self.clock.now()), &who));
        *found = Some(Found {
            at,
            who,
            reach: reach.clone(),
        });
        Ok(reach)
    }

    /// Writes down that this node closed a connection at once.
    async fn turned_away(&self, vm: VmId, incarnation: Incarnation, reason: GuestRefusal) {
        tracing::debug!(%vm, ?reason, "turned a guest away");
        let found = self.guests.found(vm);
        let last = (found.lock().await.as_ref())
            .map(|last| last.who.clone())
            .filter(|who| who.incarnation == incarnation);
        // Asking the host each time would make a flood expensive.
        let who = match last {
            Some(who) => Some(who),
            None => self.guest(vm, incarnation).await.ok(),
        };
        if let Err(problem) = self.audit_refusal(vm, who, "connect", reason, 1).await {
            tracing::error!(%vm, %problem, "a refused connection is missing from the audit log");
        }
    }

    async fn audit_refusal(
        &self,
        vm: VmId,
        who: Option<WorkloadId>,
        op: impl Into<String>,
        reason: GuestRefusal,
        count: u32,
    ) -> Result<(), Problem> {
        let reason = serde_json::to_value(reason).map_err(internal)?;
        let record = AuditRecord {
            at: self.clock.now(),
            node: self.node.id,
            request_id: String::new(),
            principal: who.map(Principal::Workload),
            op: op.into(),
            target: ScopePath::Vm(vm).to_string(),
            verdict: Verdict::Refused {
                reason: reason.as_str().unwrap_or("unknown").to_owned(),
            },
            peer: PeerKind::Guest,
            proof: None,
            count,
        };
        self.around.audit(record).await
    }
}

/// Resolves when something was written about the VM.
async fn news(events: &mut broadcast::Receiver<Event>, vm: &str) {
    loop {
        match events.recv().await {
            Ok(event) if event.kind != Kind::Vm || event.id != vm => {}
            Ok(_) | Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => pending().await,
        }
    }
}

/// Repeats reports that were not heard and looks for children that ended without one, until the
/// service is dropped.
pub fn run_in_background(workload: &Arc<Workload>) {
    let workload = Arc::downgrade(workload);
    tokio::spawn(async move {
        let mut ticks = interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Whatever ended while this node was down told nobody.
        let mut full = true;
        for tick in 0u64.. {
            ticks.tick().await;
            let Some(workload) = Weak::upgrade(&workload) else {
                return;
            };
            // Nothing works before the other services exist.
            if workload.around.roster().is_err() {
                continue;
            }
            if let Err(problem) = workload.catch_up().await {
                tracing::debug!(%problem, "some reports have to wait");
            }
            full |= tick % TICKS_PER_FULL_SWEEP == 0;
            if full || tick % TICKS_PER_SWEEP == 0 {
                match workload.sweep(full).await {
                    Ok(()) => full = false,
                    Err(problem) => tracing::warn!(%problem, "cannot check the VMs of guests"),
                }
            }
        }
    });
}

fn workload_of(permit: &Permit) -> Result<&WorkloadId, Problem> {
    match permit.principal() {
        Some(Principal::Workload(who)) => Ok(who),
        _ => Err(Problem::new(
            ProblemCode::Forbidden,
            "only a guest can ask this",
        )),
    }
}

fn node_of(permit: &Permit) -> Result<NodeId, Problem> {
    match permit.principal() {
        Some(Principal::Node { node }) => Ok(*node),
        _ => Err(Problem::new(
            ProblemCode::Forbidden,
            "only a node can ask this",
        )),
    }
}

#[async_trait]
impl WorkloadService for Workload {
    async fn attach(&self, vm: VmId, incarnation: Incarnation, conn: BoxIo) {
        let mut events = self.store.watch();
        let Ok(mut rosters) = self.around.roster_changes() else {
            tracing::debug!(%vm, "nobody can say yet what a guest may do");
            return;
        };
        let _seat = match self.guests.seat(vm, self.clock.monotonic()) {
            Ok(seat) => seat,
            Err(reason) => {
                drop(conn);
                self.turned_away(vm, incarnation, reason).await;
                return;
            }
        };
        let mut granted = match self.standing(vm, incarnation, Instant::now()).await {
            Ok(reach) => reach,
            Err(problem) => {
                tracing::debug!(%vm, %problem, "closed the connection of a guest");
                return;
            }
        };
        let (io, leash) = tether(conn);
        let peer = PeerIdentity::Guest { vm, incarnation };
        if self.incoming.send(Incoming { io, peer }).await.is_err() {
            tracing::warn!(%vm, "nobody serves guests");
            return;
        }
        let id = vm.to_string();
        loop {
            let asleep = Instant::now();
            let since = tokio::select! {
                () = leash.closed.cancelled() => return,
                () = news(&mut events, &id) => Instant::now(),
                Ok(()) = rosters.changed() => Instant::now(),
                () = sleep(RECHECK) => asleep,
            };
            match self.standing(vm, incarnation, since).await {
                // What was gained counts as well, or losing it again would go unnoticed.
                Ok(now) if kept(&granted, &now) => granted = now,
                _ => {
                    tracing::debug!(%vm, "a guest lost what its connection was good for");
                    return;
                }
            }
        }
    }

    async fn identity(&self, vm: VmId, incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        self.guest(vm, incarnation).await
    }

    async fn refused(&self, refusals: GuestRefusals) -> Result<(), Problem> {
        let GuestRefusals {
            vm,
            reason,
            method,
            path_prefix,
            count,
        } = refusals;
        // The limits on what the guest wrote are the proxy's, which may have been taken over.
        let cleaned = GuestRefused::new(reason, &method, &path_prefix, count);
        let who = (self.around.vm(vm).await.ok()).and_then(|target| guest_of(target, self.node.id));
        let op = format!("{} {}", cleaned.method, cleaned.path_prefix);
        self.audit_refusal(vm, who, op, reason, count).await
    }

    async fn self_info(&self, permit: &Permit) -> Result<SelfInfo, Problem> {
        permit.require(ops::SELF_GET.spec.id)?;
        let who = workload_of(permit)?;
        let vm = self.around.describe(who).await?;
        Ok(SelfInfo {
            identity: who.clone(),
            name: vm.metadata.name,
            expires_at: vm.status.expires_at,
        })
    }

    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem> {
        permit.require(ops::SELF_METADATA.spec.id)?;
        let who = workload_of(permit)?;
        let vm = self.around.describe(who).await?;
        let cloud_init = vm.spec.cloud_init.unwrap_or_default();
        Ok(SelfMetadata {
            id: who.vm,
            name: vm.metadata.name,
            hostname: cloud_init.hostname,
            ssh_authorized_keys: cloud_init.ssh_authorized_keys,
        })
    }

    async fn quota(&self, permit: &Permit) -> Result<Quota, Problem> {
        permit.require(ops::SELF_QUOTA.spec.id)?;
        let who = workload_of(permit)?;
        let (roster, now) = (self.around.roster()?, self.clock.now());
        if roster.home() == self.node.id {
            let grants = self.ledger.quota(&roster, now, who).await?;
            return Ok(Quota { grants });
        }
        if reach(&roster.auth(self.node.id, now), who).is_empty() {
            return Ok(Quota::default());
        }
        Err(
            Problem::not_implemented("the quota on another node than the home node")
                .with_hint(roster.home().to_string()),
        )
    }

    async fn ready(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require(ops::SELF_READY.spec.id)?;
        let who = workload_of(permit)?;
        let name = self.around.describe(who).await?.metadata.name;
        let ready = Ready {
            vm: who.vm,
            incarnation: who.incarnation,
        };
        let event = NewEvent {
            at: self.clock.now(),
            kind: Kind::Vm,
            action: EventAction::Status,
            id: who.vm.to_string(),
            name: Some(name),
            project: Some(who.project.clone()),
            message: "the guest is ready".to_owned(),
        };
        let write = self.store.write(move |tx| {
            let last = tx.get::<Ready>(&ready.vm.to_string())?;
            // One event for each run, so a guest cannot fill the log.
            if last.is_none_or(|last| last.record.incarnation != ready.incarnation) {
                tx.put(&ready, Expect::Any)?;
                tx.append_event(event)?;
            }
            Ok(())
        });
        Ok(write.await?)
    }

    async fn delete_self(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require(ops::SELF_DELETE.spec.id)?;
        workload_of(permit)?;
        self.around.delete(permit).await
    }

    async fn lease(
        &self,
        who: &WorkloadId,
        grant: Option<&Name>,
        demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        let roster = self.around.roster()?;
        let wish = Wish { who, grant, demand };
        let request = rand::random();
        let signed = if roster.home() == self.node.id {
            let peer = PeerKind::Guest;
            self.lend(&roster, request, wish, peer).await?
        } else {
            self.borrow(&roster, request, wish).await?
        };
        let child = signed.peek_unverified()?.child;
        self.children.leased(child, signed.clone()).await?;
        Ok(signed)
    }

    async fn settle(&self, record: Signed<VmRecord>) -> Result<(), Problem> {
        let roster = self.around.roster()?;
        let vm = verified(&roster, &record)?.vm;
        let child = self.children.landed(vm, record).await?;
        match self.report(&roster, &child).await {
            Err(problem) if is_transient(&problem) => {
                tracing::warn!(%vm, %problem, "will tell the home node later where a VM is");
                Ok(())
            }
            told => told,
        }
    }

    async fn release(&self, vm: VmId) -> Result<(), Problem> {
        self.children.gone(vm).await?;
        self.guests.forget(vm);
        let forget =
            self.store.write(
                move |tx| match tx.delete::<Ready>(&vm.to_string(), Expect::Any) {
                    Err(StoreError::Missing) => Ok(()),
                    result => result,
                },
            );
        forget.await?;
        if let Err(problem) = self.report_gone(&*self.around.roster()?, vm).await {
            tracing::warn!(%vm, %problem, "the home node did not take the end of a VM");
        }
        Ok(())
    }

    async fn usage(&self, grant: &Name) -> Result<Option<Usage>, Problem> {
        let roster = self.around.roster()?;
        if roster.home() != self.node.id {
            return Ok(None);
        }
        let Some(grant) = roster.policy().unique(PolicyKind::Grant, grant) else {
            return Ok(Some(Usage::default()));
        };
        let usage = self.ledger.usage(&roster, self.clock.now(), &grant).await?;
        Ok(Some(usage))
    }

    async fn grant_lease(
        &self,
        permit: &Permit,
        request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        permit.require(ops::NODERPC_LEASE.spec.id)?;
        self.answer_lease(workload_of(permit)?, request).await
    }

    async fn settle_lease(&self, permit: &Permit, request: SettleRequest) -> Result<(), Problem> {
        permit.require(ops::NODERPC_SETTLE.spec.id)?;
        node_of(permit)?;
        self.take_settled(&*self.around.roster()?, &request).await
    }

    async fn end_lease(&self, permit: &Permit, request: UnleaseRequest) -> Result<(), Problem> {
        permit.require(ops::NODERPC_UNLEASE.spec.id)?;
        let node = node_of(permit)?;
        let (roster, now) = (self.around.roster()?, self.clock.now());
        self.ledger.release(&roster, now, request.child, node).await
    }
}
