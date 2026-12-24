use berth_api::{
    CreateVm, DeleteVmQuery, List, ListQuery, NoBody, NoPath, NoQuery, Operation, OperationPath,
    OperationQuery, PlanReply, PlanRequest, PowerQuery, Problem, ProblemCode, ProjectQuery, Vm,
    VmCreated, VmPath, ops,
};
use berth_auth::{Privilege, Target};
use berth_service::{Ask, DeleteOptions, Needs, PowerOptions, PowerVerb, WriteOptions};
use berth_types::{Millis, Name, NodeId, VmId, VmRef};

use super::{
    call::{Call, validated},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_LIST, list);
    routes.add(&ops::VM_CREATE, create);
    routes.add(&ops::VM_GET, get);
    routes.add(&ops::VM_DELETE, delete);
    routes.add(&ops::VM_START, |call, path, query, _| {
        power(call, path, query, PowerVerb::Start)
    });
    routes.add(&ops::VM_STOP, |call, path, query, _| {
        power(call, path, query, PowerVerb::Stop)
    });
    routes.add(&ops::VM_RESTART, |call, path, query, _| {
        power(call, path, query, PowerVerb::Restart)
    });
    routes.add(&ops::VM_RESET, |call, path, query, _| {
        power(call, path, query, PowerVerb::Reset)
    });
    routes.add(&ops::PLACEMENT_PLAN, plan);
    routes.add(&ops::OPERATION_LIST, operations);
    routes.add(&ops::OPERATION_GET, operation);
}

/// User data often holds passwords, so only those who may change it can read it.
fn redacted(call: &Call, vm: Vm, target: &Target) -> Result<Vm, Problem> {
    let may_read = call.privileges(target)?.contains(&Privilege::VmConfigure);
    Ok(if may_read { vm } else { vm.without_user_data() })
}

async fn list(call: Call, _: NoPath, query: ListQuery, _: NoBody) -> Result<List<Vm>, Problem> {
    call.audit_list().await?;
    call.check_alone(query.local)?;
    let vms = call.deps().late.vms()?;
    let mut items = Vec::new();
    for vm in vms.list(call.principal()?).await? {
        if query.project.is_some() && vm.metadata.project != query.project {
            continue;
        }
        let id: VmId = vm.metadata.id.parse().map_err(internal)?;
        let target = match vms.target(&VmRef::Id(id), &Name::default_project()).await {
            Ok(target) => target,
            Err(problem) if problem.code == ProblemCode::NotFound => continue,
            Err(problem) => return Err(problem),
        };
        if call.may(&target) {
            items.push(redacted(&call, vm, &target)?);
        }
    }
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

fn internal(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Internal, error.to_string())
}

fn needs(call: &Call, create: &CreateVm, candidates: &[NodeId]) -> Result<Needs, Problem> {
    let nodes = call.deps().late.fleet()?.node_facts();
    Needs::of(&Ask {
        create,
        me: call.me(),
        nodes: &nodes,
        candidates,
        image_sizes: &[].into(),
        volumes: &[].into(),
    })
}

/// Images and volumes decide what else a caller needs, and nobody here knows them yet.
fn check_sources(create: &CreateVm) -> Result<(), Problem> {
    let sources = create.spec.disks.values().map(|disk| &disk.source);
    if sources
        .into_iter()
        .all(|source| *source == berth_spec::DiskSource::Blank)
    {
        return Ok(());
    }
    Err(Problem::not_implemented("disks from images and volumes"))
}

async fn create(
    call: Call,
    _: NoPath,
    _: NoQuery,
    mut create: CreateVm,
) -> Result<VmCreated, Problem> {
    validated(&create)?;
    // A signature covers the body as it came, so only a caller without one can leave the id out.
    let body = if create.id.is_some() {
        call.body.to_vec()
    } else if call.is_signed()? {
        return Err(invalid("a signed create has to choose the id of the VM"));
    } else {
        create.id = Some(VmId::new(call.deps().clock.now(), rand::random()));
        serde_json::to_vec(&create).map_err(internal)?
    };
    let target = Target::new_vm(create.project.clone(), call.me());
    if let Err(problem) = check_sources(&create) {
        call.permit(target, None).await?;
        return Err(problem);
    }
    let candidates = call.candidates()?;
    let needs = needs(&call, &create, &candidates)?;
    let permit = call.permit(target, Some(&needs)).await?;
    let evidence = call.evidence(&body, candidates)?;
    let placement = call.deps().late.placement()?;
    placement
        .create(&permit, create, body, evidence, call.manager()?)
        .await
}

async fn plan(
    call: Call,
    _: NoPath,
    _: NoQuery,
    request: PlanRequest,
) -> Result<PlanReply, Problem> {
    validated(&request)?;
    let create = CreateVm {
        id: None,
        name: Name::root_disk(),
        project: request.project.clone(),
        labels: berth_types::Labels::default(),
        spec: request.spec.clone(),
        pins: [].into(),
    };
    let target = Target::new_vm(create.project.clone(), call.me());
    if let Err(problem) = check_sources(&create) {
        call.permit(target, None).await?;
        return Err(problem);
    }
    let needs = needs(&call, &create, &[call.me()])?;
    let permit = call.permit(target, Some(&needs)).await?;
    call.deps().late.placement()?.plan(&permit, request).await
}

async fn get(call: Call, path: VmPath, query: ProjectQuery, _: NoBody) -> Result<Vm, Problem> {
    let target = call.vm(&path.vm, query.project).await?;
    let permit = call.permit(target, None).await?;
    let vm = call.deps().late.vms()?.get(&permit).await?;
    redacted(&call, vm, permit.target())
}

async fn delete(
    call: Call,
    path: VmPath,
    query: DeleteVmQuery,
    _: NoBody,
) -> Result<Operation, Problem> {
    let target = call.vm(&path.vm, query.project).await?;
    let permit = call.permit(target, None).await?;
    let options = DeleteOptions {
        power_off: query.force,
        keep_volumes: query.keep_volumes,
        write: WriteOptions {
            force: query.override_manager,
            if_match: call.if_match()?,
            manager: call.manager()?,
            ..WriteOptions::default()
        },
    };
    call.deps().late.vms()?.delete(&permit, options).await
}

async fn power(
    call: Call,
    path: VmPath,
    query: PowerQuery,
    verb: PowerVerb,
) -> Result<Operation, Problem> {
    let target = call.vm(&path.vm, query.project).await?;
    let permit = call.permit(target, None).await?;
    let options = PowerOptions {
        force: query.force,
        graceful: (query.timeout_seconds).map(|seconds| Millis(u64::from(seconds) * 1_000)),
    };
    call.deps().late.vms()?.power(&permit, verb, options).await
}

async fn operations(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<Operation>, Problem> {
    call.audit_list().await?;
    call.check_alone(query.local)?;
    let vms = call.deps().late.vms()?;
    let mut items = Vec::new();
    for operation in vms.operations(call.principal()?).await? {
        let target = vms.operation_target(operation.id).await?;
        let in_project = query.project.is_none() || target.project == query.project;
        if in_project && call.may(&target) {
            items.push(operation);
        }
    }
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn operation(
    call: Call,
    path: OperationPath,
    query: OperationQuery,
    _: NoBody,
) -> Result<Operation, Problem> {
    if let Some(node) = &query.node {
        let target = call.deps().late.fleet()?.node_target(node).await;
        if target.is_ok_and(|target| target.node != Some(call.me())) {
            return Err(Problem::not_implemented("operations of other nodes"));
        }
    }
    let target = call.operation(path.operation).await?;
    let permit = call.permit(target, None).await?;
    call.deps().late.vms()?.operation(&permit).await
}
