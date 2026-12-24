use async_trait::async_trait;
use berth_api::{
    Applied, CloneVm, DesiredPower, Event, EventQuery, LocateReply, LocateRequest, Operation,
    PatchVm, Problem, ProblemCode, PutVm, Vm, VmCreated,
};
use berth_auth::{Permit, Principal, Signed, Target};
use berth_fleet_core::VmRecord;
use berth_ops::VmOp;
use berth_service::{
    About, DeleteOptions, PowerOptions, PowerVerb, StreamRequest, VmService, VmStream, WriteOptions,
};
use berth_spec::RunStrategy;
use berth_store::{StoreError, Version};
use berth_types::{Millis, Name, OperationId, VmRef};
use tokio::sync::mpsc;

use crate::{
    Handle, Node,
    operations::no_vm,
    records::{OperationRow, VmRow},
    render::graceful,
};

/// A version that was never given out cannot be the current one.
fn version(resource_version: &str) -> Result<Version, Problem> {
    let version = resource_version.parse().map(Version);
    version.map_err(|_| Problem::from(StoreError::Stale))
}

impl Node {
    /// Why an operation failed, if it did.
    pub async fn failure(&self, id: OperationId) -> Result<Option<Problem>, Problem> {
        Ok(self.operation_row(id).await?.operation.error)
    }

    async fn operation_row(&self, id: OperationId) -> Result<OperationRow, Problem> {
        let key = id.to_string();
        let row = self.deps.store.read(move |tx| tx.get::<OperationRow>(&key));
        let row = row
            .await?
            .ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such operation"))?;
        Ok(row.record)
    }
}

#[async_trait]
impl VmService for Handle {
    async fn list(&self, _principal: &Principal) -> Result<Vec<Vm>, Problem> {
        let rows = self.deps.store.read(|tx| tx.list::<VmRow>()).await?;
        let units = self.units().await?;
        let mut vms = Vec::with_capacity(rows.len());
        for row in rows {
            vms.push(self.view(row, &units).await?);
        }
        Ok(vms)
    }

    async fn target(&self, vm: &VmRef, project: &Name) -> Result<Target, Problem> {
        let row = match vm {
            VmRef::Id(id) => self.row(*id).await?.record,
            VmRef::Name(name) => {
                let rows = self.deps.store.read(|tx| tx.list::<VmRow>()).await?;
                let mut rows = rows.into_iter().map(|row| row.record);
                rows.find(|row| (&row.project, &row.name) == (project, name))
                    .ok_or_else(no_vm)?
            }
        };
        let units = self.units().await?;
        let unit = units.iter().find(|unit| unit.vm == row.id);
        let incarnation = unit
            .filter(|unit| !unit.vmm.is_down())
            .and_then(|unit| unit.incarnation);
        Ok(row.target(self.deps.node.id, incarnation))
    }

    async fn get(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require("vm.get")?;
        let row = self.row(permit.vm_id()?).await?;
        self.view(row, &self.units().await?).await
    }

    async fn put(
        &self,
        permit: &Permit,
        _vm: PutVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require("vm.put")?;
        Err(Problem::not_implemented("vm.put"))
    }

    async fn patch(
        &self,
        permit: &Permit,
        _patch: PatchVm,
        _options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require("vm.patch")?;
        Err(Problem::not_implemented("vm.patch"))
    }

    async fn delete(&self, permit: &Permit, options: DeleteOptions) -> Result<Operation, Problem> {
        permit.require("vm.delete")?;
        let DeleteOptions {
            power_off,
            keep_volumes,
            write,
        } = options;
        if keep_volumes {
            return Err(Problem::not_implemented("keeping the volumes of a VM"));
        }
        if write.dry_run {
            return Err(Problem::not_implemented("a dry run of a deletion"));
        }
        let vm = permit.vm_id()?;
        let expected = write.if_match.as_deref().map(version).transpose()?;
        self.begin(vm, expected, move |row| {
            row.desired_power = DesiredPower::Stopped;
            Ok(VmOp::Delete {
                vm,
                graceful: if power_off {
                    Millis(0)
                } else {
                    graceful(&row.spec)
                },
                volumes: row.own_volumes(),
            })
        })
        .await
    }

    async fn power(
        &self,
        permit: &Permit,
        verb: PowerVerb,
        options: PowerOptions,
    ) -> Result<Operation, Problem> {
        permit.require(verb.op())?;
        let vm = permit.vm_id()?;
        self.begin(vm, None, move |row| {
            let graceful = if options.force {
                Millis(0)
            } else {
                options.graceful.unwrap_or_else(|| graceful(&row.spec))
            };
            let (op, desired) = match verb {
                PowerVerb::Start => (VmOp::Start { vm, define: None }, DesiredPower::Running),
                PowerVerb::Stop => (VmOp::Stop { vm, graceful }, DesiredPower::Stopped),
                PowerVerb::Restart => {
                    let define = None;
                    let op = VmOp::Restart {
                        vm,
                        graceful,
                        define,
                    };
                    (op, DesiredPower::Running)
                }
                PowerVerb::Reset => return Err(Problem::not_implemented("vm.reset")),
            };
            if desired == DesiredPower::Running && row.spec.run_strategy == RunStrategy::Halted {
                let detail = "the run strategy of the VM is halted";
                return Err(Problem::new(ProblemCode::Conflict, detail));
            }
            row.desired_power = desired;
            Ok(op)
        })
        .await
    }

    async fn unlock(&self, permit: &Permit) -> Result<Vm, Problem> {
        permit.require("vm.unlock")?;
        Err(Problem::not_implemented("vm.unlock"))
    }

    async fn clone_vm(&self, permit: &Permit, _clone: CloneVm) -> Result<VmCreated, Problem> {
        permit.require("vm.clone")?;
        Err(Problem::not_implemented("vm.clone_vm"))
    }

    async fn stream(&self, permit: &Permit, request: StreamRequest) -> Result<VmStream, Problem> {
        permit.require(request.op())?;
        Err(Problem::not_implemented("vm.stream"))
    }

    async fn operations(&self, _principal: &Principal) -> Result<Vec<Operation>, Problem> {
        let rows = self.deps.store.read(|tx| tx.list::<OperationRow>());
        let rows = rows.await?.into_iter();
        Ok(rows.map(|row| row.record.operation).collect())
    }

    async fn operation_target(&self, operation: OperationId) -> Result<Target, Problem> {
        Ok(self.operation_row(operation).await?.target())
    }

    async fn operation(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require("operation.get")?;
        let id = permit.operation_id()?;
        Ok(self.operation_row(id).await?.operation)
    }

    async fn events(
        &self,
        _principal: &Principal,
        _query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem> {
        Err(Problem::not_implemented("vm.events"))
    }

    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        Err(Problem::not_implemented("vm.records"))
    }

    async fn held(&self, permit: &Permit, _request: LocateRequest) -> Result<LocateReply, Problem> {
        permit.require("noderpc.locate")?;
        Err(Problem::not_implemented("vm.held"))
    }
}
