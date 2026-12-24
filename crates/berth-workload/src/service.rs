use std::{future::pending, sync::Arc, time::Duration};

use async_trait::async_trait;
use berth_api::{
    AuditRecord, Event, EventAction, Kind, LeaseReply, LeaseRequest, Operation, PeerKind, Problem,
    ProblemCode, Quota, SelfInfo, SelfMetadata, SettleRequest, UnleaseRequest, Verdict,
};
use berth_auth::{Demand, Lease, Permit, Principal, ScopePath, Signed, WorkloadId};
use berth_fleet_core::VmRecord;
use berth_service::{Clock, GuestRefusals, NodeIdentity, WorkloadService};
use berth_store::{Expect, NewEvent, Record, Store, StoreError};
use berth_transport::{BoxIo, Incoming, PeerIdentity};
use berth_types::{Incarnation, Name, VmId};
use berth_vmm_proto::{GuestRefusal, GuestRefused};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{
        broadcast::{self, error::RecvError},
        mpsc,
    },
    time::{Instant, sleep},
};

use crate::{
    around::Around,
    guests::{Found, Guests, Reach, guest_of, kept, reach, tether},
};

/// How often the open connections of a guest look for a change that no event announced, such as a
/// grant that expired.
const RECHECK: Duration = Duration::from_secs(1);

pub struct Workload {
    node: NodeIdentity,
    clock: Arc<dyn Clock>,
    around: Arc<dyn Around>,
    store: Store,
    guests: Guests,
    incoming: mpsc::Sender<Incoming>,
}

/// The run of a VM that last said it is ready.
#[derive(Serialize, Deserialize)]
struct Ready {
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
            guests: Guests::default(),
            node,
            clock,
            around,
            store,
            incoming,
        }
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
        let reason = serde_json::to_value(reason)
            .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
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

fn workload_of(permit: &Permit) -> Result<&WorkloadId, Problem> {
    match permit.principal() {
        Some(Principal::Workload(who)) => Ok(who),
        _ => Err(Problem::new(
            ProblemCode::Forbidden,
            "only a guest can ask this",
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
        permit.require("self.get")?;
        let who = workload_of(permit)?;
        let vm = self.around.describe(who).await?;
        Ok(SelfInfo {
            identity: who.clone(),
            name: vm.metadata.name,
            expires_at: vm.status.expires_at,
        })
    }

    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem> {
        permit.require("self.metadata")?;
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
        permit.require("self.quota")?;
        let who = workload_of(permit)?;
        let roster = self.around.roster()?;
        if reach(&roster.auth(self.node.id, self.clock.now()), who).is_empty() {
            return Ok(Quota::default());
        }
        Err(Problem::not_implemented("workload.quota"))
    }

    async fn ready(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("self.ready")?;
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
        permit.require("self.delete")?;
        workload_of(permit)?;
        self.around.delete(permit).await
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        Err(Problem::not_implemented("workload.lease"))
    }

    async fn settle(&self, _record: Signed<VmRecord>) -> Result<(), Problem> {
        Err(Problem::not_implemented("workload.settle"))
    }

    async fn release(&self, vm: VmId) -> Result<(), Problem> {
        self.guests.forget(vm);
        let forget =
            self.store.write(
                move |tx| match tx.delete::<Ready>(&vm.to_string(), Expect::Any) {
                    Err(StoreError::Missing) => Ok(()),
                    result => result,
                },
            );
        Ok(forget.await?)
    }

    async fn grant_lease(
        &self,
        permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        permit.require("noderpc.lease")?;
        Err(Problem::not_implemented("workload.grant_lease"))
    }

    async fn settle_lease(&self, permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        permit.require("noderpc.settle")?;
        Err(Problem::not_implemented("workload.settle_lease"))
    }

    async fn end_lease(&self, permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        permit.require("noderpc.unlease")?;
        Err(Problem::not_implemented("workload.end_lease"))
    }
}
