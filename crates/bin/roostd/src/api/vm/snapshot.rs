use std::collections::BTreeSet;

use roost_api::{
    NoBody, Operation, Problem, ProblemCode, ProjectQuery, SnapshotObject, SnapshotVm, Vm, VmPath,
    VmSnapshots, ops,
};
use roost_auth::{Permit, Target};
use roost_service::settings;
use roost_spec::FirmwareKind;
use roost_types::Name;

use super::super::{call::Call, routes::Routes};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_SNAPSHOT_LIST, list);
    routes.add(&ops::VM_SNAPSHOT_CREATE, change);
    routes.add(&ops::VM_SNAPSHOT_RESTORE, change);
    routes.add(&ops::VM_SNAPSHOT_DELETE, delete);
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
    let (vm, nodes) = (
        call.current().await?,
        call.deps().late.fleet()?.node_facts(),
    );
    // Without `..`, so that somebody decides whether a new field names an object.
    let SnapshotVm { name: _ } = &request;
    // Disks and EFI variables are copied within their pools.
    let facts = |SnapshotObject::Pool| {
        let spec = settings::of_vm(&vm)?.spec;
        let disks = spec.disks.values();
        let mut pools: BTreeSet<_> = disks.map(|disk| disk.storage.clone()).collect();
        if spec.firmware.kind == FirmwareKind::Uefi {
            pools.insert(Name::default_storage());
        }
        let target = |pool| Target::storage(pool, call.me(), &nodes);
        Ok(pools.into_iter().map(target).collect())
    };
    let permit = call.permit_with(target, &facts).await?;
    apply(&call, &permit, request, &vm).await
}

async fn delete(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    request: SnapshotVm,
) -> Result<Operation, Problem> {
    let target = call.found()?;
    call.screen(target).await?;
    let vm = call.current().await?;
    let permit = call.permit(target).await?;
    apply(&call, &permit, request, &vm).await
}

async fn apply(
    call: &Call,
    permit: &Permit,
    request: SnapshotVm,
    vm: &Vm,
) -> Result<Operation, Problem> {
    let options = call.write_options()?;
    if options.if_match.is_none() {
        return Err(Problem::new(
            ProblemCode::PreconditionFailed,
            "changing a snapshot requires If-Match with the VM's current resource version",
        ));
    }
    let seen = &vm.metadata.resource_version;
    options.check_version(Some(seen))?;
    let vms = call.deps().late.vms()?;
    vms.snapshot(permit, request, seen).await
}
