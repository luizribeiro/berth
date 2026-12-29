mod change;
mod copy;
mod moving;
mod snapshot;

use roost_api::{
    DeleteVmQuery, List, ListQuery, LogQuery, NoBody, NoPath, Operation, OperationPath,
    OperationQuery, PowerQuery, Problem, ProblemCode, ProjectQuery, Vm, VmLog, VmPath, ops,
};
use roost_auth::{Denied, DenyCode, Principal, Privilege, Signed, Target};
use roost_fleet_core::VmRecord;
use roost_service::{DeleteOptions, PowerOptions, PowerVerb};
use roost_spec::{FieldError, code};
use roost_types::{MAX_GRACEFUL_SECONDS, Millis, VmId};

pub(super) use self::moving::Transfers;
use super::{call::Call, routes::Routes};

/// How often to decide at most when a VM changes each time after the API looked at it.
const ATTEMPTS: u32 = 5;

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_LIST, list);
    routes.add(&ops::VM_GET, get);
    routes.add(&ops::VM_LOG, log);
    routes.add(&ops::VM_PROCESSES, processes);
    routes.add(&ops::VM_LOCATE, locate);
    change::add(routes);
    routes.add(&ops::VM_DELETE, delete);
    routes.add(&ops::VM_START, |call, _, query, _| {
        power(call, query, PowerVerb::Start)
    });
    routes.add(&ops::VM_STOP, |call, _, query, _| {
        power(call, query, PowerVerb::Stop)
    });
    routes.add(&ops::VM_RESTART, |call, _, query, _| {
        power(call, query, PowerVerb::Restart)
    });
    routes.add(&ops::VM_PAUSE, |call, _, _, _| set_paused(call, true));
    routes.add(&ops::VM_RESUME, |call, _, _, _| set_paused(call, false));
    routes.add(&ops::VM_RESET, |call, _, query, _| {
        power(call, query, PowerVerb::Reset)
    });
    routes.add(&ops::VM_UNLOCK, unlock);
    snapshot::add(routes);
    copy::add(routes);
    moving::add(routes);
    routes.add(&ops::OPERATION_LIST, operations);
    routes.add(&ops::OPERATION_GET, operation);
}

/// Whether the service that applies the manifest asks about a VM that somebody else made. It acts as
/// root for a name in the manifest, and the VM that has the name need not be the one that root meant.
fn is_of_others(call: &Call, target: &Target) -> bool {
    let manifest = call.principal().ok().and_then(Principal::manifest);
    manifest.is_some() && manifest != target.managed_by
}

/// User data often holds passwords, so whoever sees it can log in.
pub(super) fn redacted(call: &Call, vm: Vm, target: &Target) -> Vm {
    if call.has(Privilege::VmCredentials, target) && !is_of_others(call, target) {
        vm
    } else {
        vm.without_user_data()
    }
}

/// The object may be gone by the time that somebody asks what it was.
fn unless_gone<T>(found: Result<T, Problem>) -> Result<Option<T>, Problem> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(problem) if problem.code == ProblemCode::NotFound => Ok(None),
        Err(problem) => Err(problem),
    }
}

async fn list(call: Call, _: NoPath, query: ListQuery, _: NoBody) -> Result<List<Vm>, Problem> {
    call.audit_list().await?;
    let service = call.deps().late.vms()?;
    let vms = service.list(call.principal()?).await?;
    // A VM may be gone by now.
    let targets = service.targets().await?;
    let mut items = Vec::new();
    for vm in vms {
        if query.project.is_some() && vm.metadata.project != query.project {
            continue;
        }
        let id: VmId = vm.metadata.id.parse().map_err(internal)?;
        if let Some(target) = targets.get(&id).filter(|target| call.may(target)) {
            items.push(redacted(&call, vm, target));
        }
    }
    let is_from = |vm: &Vm, node| vm.status.node.id == node;
    let unreachable = call.ask_others(query.local, &mut items, is_from).await?;
    Ok(List { items, unreachable })
}

pub fn internal(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Internal, error.to_string())
}

async fn get(call: Call, _: VmPath, _: ProjectQuery, _: NoBody) -> Result<Vm, Problem> {
    let permit = call.permit_found().await?;
    let vm = call.deps().late.vms()?.get(&permit).await?;
    Ok(redacted(&call, vm, permit.target()))
}

async fn processes(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    _: NoBody,
) -> Result<roost_api::VmProcesses, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.vms()?.processes(&permit).await
}

async fn log(call: Call, _: VmPath, query: LogQuery, _: NoBody) -> Result<VmLog, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.vms()?.log(&permit, query.previous).await
}

async fn locate(
    call: Call,
    path: VmPath,
    query: ProjectQuery,
    _: NoBody,
) -> Result<Signed<VmRecord>, Problem> {
    let (target, record) = call.locate(&path.vm, query.project).await?;
    call.permit(&target).await?;
    Ok(record)
}

async fn delete(
    call: Call,
    _: VmPath,
    query: DeleteVmQuery,
    _: NoBody,
) -> Result<Operation, Problem> {
    if query.keep_volumes && call.guest()?.is_some() {
        let vm = call.found()?;
        call.screen(vm).await?;
        let detail = "the disks of a VM that a guest made go with it, or no grant would count them";
        let denied = Denied::new(DenyCode::GuestNever, detail);
        return Err(call.deny(vm, denied).await?);
    }
    let permit = call.permit_found().await?;
    let options = DeleteOptions {
        power_off: query.force,
        keep_volumes: query.keep_volumes,
        write: call.delete_options(false, query.override_manager)?,
    };
    call.deps().late.vms()?.delete(&permit, options).await
}

async fn set_paused(call: Call, paused: bool) -> Result<Operation, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.vms()?.set_paused(&permit, paused).await
}

async fn power(call: Call, query: PowerQuery, verb: PowerVerb) -> Result<Operation, Problem> {
    if (query.timeout_seconds).is_some_and(|seconds| seconds > MAX_GRACEFUL_SECONDS) {
        return Err(Problem::unprocessable(vec![FieldError {
            path: "timeoutSeconds".to_owned(),
            code: code::OUT_OF_RANGE.to_owned(),
            message: format!("must be at most {MAX_GRACEFUL_SECONDS}"),
        }]));
    }
    let permit = call.permit_found().await?;
    let options = PowerOptions {
        force: query.force,
        graceful: (query.timeout_seconds).map(|seconds| Millis(u64::from(seconds) * 1_000)),
    };
    call.deps().late.vms()?.power(&permit, verb, options).await
}

async fn unlock(call: Call, _: VmPath, _: ProjectQuery, _: NoBody) -> Result<Vm, Problem> {
    let permit = call.permit_found().await?;
    let vm = call.deps().late.vms()?.unlock(&permit).await?;
    Ok(redacted(&call, vm, permit.target()))
}

impl Call {
    pub(super) async fn current(&self) -> Result<Vm, Problem> {
        let id = self.found()?.vm.map(|id| id.to_string());
        let vms = self.deps().late.vms()?.list(self.principal()?).await?;
        let mut vms = vms.into_iter();
        vms.find(|vm| Some(&vm.metadata.id) == id.as_ref())
            .ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such VM"))
    }
}

async fn operations(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<Operation>, Problem> {
    call.audit_list().await?;
    let vms = call.deps().late.vms()?;
    let mut items = Vec::new();
    for operation in vms.operations(call.principal()?).await? {
        let target = unless_gone(vms.operation_target(operation.id).await)?;
        let Some(target) = target else {
            continue;
        };
        let in_project = query.project.is_none() || target.project == query.project;
        if in_project && call.may(&target) {
            items.push(operation);
        }
    }
    let is_from = |operation: &Operation, node| operation.node == node;
    let unreachable = call.ask_others(query.local, &mut items, is_from).await?;
    Ok(List { items, unreachable })
}

async fn operation(
    call: Call,
    path: OperationPath,
    _: OperationQuery,
    _: NoBody,
) -> Result<Operation, Problem> {
    let target = call.operation(path.operation).await?;
    let permit = call.permit(&target).await?;
    call.deps().late.vms()?.operation(&permit).await
}
