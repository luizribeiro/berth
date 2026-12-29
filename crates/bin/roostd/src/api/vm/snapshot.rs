use std::{collections::BTreeSet, sync::Arc};

use roost_api::{
    NoBody, Operation, Problem, ProblemCode, ProjectQuery, SnapshotObject, SnapshotVm, Vm, VmPath,
    VmSnapshots, ops,
};
use roost_auth::{Nodes, Target};
use roost_service::{Facts, settings};
use roost_spec::FirmwareKind;
use roost_types::{Name, NodeId};

use super::super::{call::Call, routes::Routes};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_SNAPSHOT_LIST, list);
    routes.add(&ops::VM_SNAPSHOT_CREATE, change);
    routes.add(&ops::VM_SNAPSHOT_RESTORE, change);
    routes.add(&ops::VM_SNAPSHOT_DELETE, change);
}

/// A VM whose disks and EFI variables are copied within their pools.
struct Saved {
    vm: Vm,
    me: NodeId,
    nodes: Arc<Nodes>,
}

impl Facts for Saved {
    type Object = SnapshotObject;

    fn touched(&self, object: SnapshotObject) -> Result<Vec<Target>, Problem> {
        match object {
            SnapshotObject::Pool => {
                let spec = settings::of_vm(&self.vm)?.spec;
                let disks = spec.disks.values();
                let mut pools: BTreeSet<_> = disks.map(|disk| disk.storage.clone()).collect();
                if spec.firmware.kind == FirmwareKind::Uefi {
                    pools.insert(Name::default_storage());
                }
                let target = |pool| Target::storage(pool, self.me, &self.nodes);
                Ok(pools.into_iter().map(target).collect())
            }
        }
    }
}

async fn list(call: Call, _: VmPath, _: ProjectQuery, _: NoBody) -> Result<VmSnapshots, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.vms()?.snapshots(&permit).await
}

async fn change(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    request: SnapshotVm,
) -> Result<Operation, Problem> {
    let target = call.found()?;
    call.screen(target).await?;
    let saved = Saved {
        vm: call.current().await?,
        me: call.me(),
        nodes: call.deps().late.fleet()?.node_facts(),
    };
    let permit = call.permit_with(target, &saved).await?;
    let options = call.write_options()?;
    if options.if_match.is_none() {
        return Err(Problem::new(
            ProblemCode::PreconditionFailed,
            "changing a snapshot requires If-Match with the VM's current resource version",
        ));
    }
    let seen = &saved.vm.metadata.resource_version;
    options.check_version(Some(seen))?;
    let vms = call.deps().late.vms()?;
    vms.snapshot(&permit, request, seen).await
}
