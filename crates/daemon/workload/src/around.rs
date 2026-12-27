use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{AuditRecord, Operation, Problem, ProblemCode, Vm};
use berth_auth::{Permit, Principal, Target, WorkloadId};
use berth_fleet_core::Roster;
use berth_service::{DeleteOptions, Late};
use berth_transport::Dialer;
use berth_types::{Name, VmId, VmRef};
use tokio::sync::watch;

/// What this crate needs from the other services.
#[async_trait]
pub trait Around: Send + Sync {
    fn roster(&self) -> Result<Arc<Roster>, Problem>;
    fn roster_changes(&self) -> Result<watch::Receiver<Arc<Roster>>, Problem>;
    fn dialer(&self) -> Result<Arc<dyn Dialer>, Problem>;
    /// A VM of this node, as the node knows it now.
    async fn vm(&self, vm: VmId) -> Result<Target, Problem>;
    async fn describe(&self, who: &WorkloadId) -> Result<Vm, Problem>;
    async fn delete(&self, permit: &Permit) -> Result<Operation, Problem>;
    async fn audit(&self, record: AuditRecord) -> Result<(), Problem>;
}

#[async_trait]
impl Around for Late {
    fn roster(&self) -> Result<Arc<Roster>, Problem> {
        Ok(self.fleet()?.roster())
    }

    fn roster_changes(&self) -> Result<watch::Receiver<Arc<Roster>>, Problem> {
        Ok(self.fleet()?.roster_changes())
    }

    fn dialer(&self) -> Result<Arc<dyn Dialer>, Problem> {
        Self::dialer(self)
    }

    async fn vm(&self, vm: VmId) -> Result<Target, Problem> {
        let vms = self.vms()?;
        vms.target(&VmRef::Id(vm), &Name::default_project()).await
    }

    async fn describe(&self, who: &WorkloadId) -> Result<Vm, Problem> {
        let id = who.vm.to_string();
        let vms = self.vms()?.list(&Principal::Workload(who.clone())).await?;
        let vm = vms.into_iter().find(|vm| vm.metadata.id == id);
        vm.ok_or_else(|| Problem::new(ProblemCode::NotFound, "the VM is gone"))
    }

    async fn delete(&self, permit: &Permit) -> Result<Operation, Problem> {
        let vms = self.vms()?;
        vms.delete(permit, DeleteOptions::default()).await
    }

    async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        self.access()?.audit(record).await
    }
}
