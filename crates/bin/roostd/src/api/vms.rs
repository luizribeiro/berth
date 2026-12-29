use std::{collections::BTreeSet, future::Future};

use roost_api::{
    Applied, CloneVm, CreateVm, DeleteVmQuery, List, ListQuery, LogQuery, NoBody, NoPath,
    Operation, OperationPath, OperationQuery, PatchVm, PowerQuery, Problem, ProblemCode,
    ProjectQuery, PutQuery, PutVm, RenameVm, Vm, VmCreated, VmLog, VmPath, ops,
};
use roost_auth::{Denied, DenyCode, Permit, Principal, Privilege, Signed, Target};
use roost_fleet_core::VmRecord;
use roost_service::{
    About as _, DeleteOptions, PowerOptions, PowerVerb, UNKNOWN_IMAGE, WriteOptions, settings,
};
use roost_spec::{CompleteSpec, FieldError, SpecChange, VmSpec, code};
use roost_types::{Labels, MAX_GRACEFUL_SECONDS, Millis, Name, Reach, VmId};
use serde_json::json;

use super::{
    call::{Also, Call, validated},
    routes::Routes,
};

/// How often to decide at most when a VM changes each time after the API looked at it.
const ATTEMPTS: u32 = 5;

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_LIST, list);
    routes.add(&ops::VM_GET, get);
    routes.add(&ops::VM_LOG, log);
    routes.add(&ops::VM_PROCESSES, processes);
    routes.add(&ops::VM_LOCATE, locate);
    routes.add(&ops::VM_PUT, put);
    routes.add(&ops::VM_PATCH, patch);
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
    routes.add(&ops::VM_RENAME, rename);
    routes.add(&ops::VM_SNAPSHOT_LIST, snapshots);
    routes.add(&ops::VM_SNAPSHOT_CREATE, snapshot);
    routes.add(&ops::VM_SNAPSHOT_RESTORE, snapshot);
    routes.add(&ops::VM_SNAPSHOT_DELETE, snapshot);
    routes.add(&ops::VM_MOVE, super::move_auth::move_vm);
    routes.add(&ops::VM_CLONE, clone);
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

fn has_user_data(spec: &VmSpec) -> bool {
    let cloud_init = spec.cloud_init.as_ref();
    cloud_init.is_some_and(|cloud_init| cloud_init.user_data.is_some())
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
    call.permit(&target, Also::NOTHING).await?;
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

    /// Whoever may not see the user data may not name any either: that it is the same is an answer,
    /// too.
    async fn permit_change(
        &self,
        current: &CompleteSpec,
        new: &CompleteSpec,
        names_user_data: bool,
    ) -> Result<Permit, Problem> {
        let target = self.found()?;
        if new.delegate != current.delegate && new.delegate.is_some() {
            let detail = "only a guest can pass a grant on; bind a grant to the VM instead";
            return Err(self
                .deny(target, Denied::new(DenyCode::Escalation, detail))
                .await?);
        }
        let project = target.project.clone();
        // Somebody who may use none of what a VM has can still change the rest.
        let spec = new.added_to(current);
        let named: Vec<_> = spec.image_names().cloned().collect();
        let create = CreateVm {
            id: None,
            name: Name::root_disk(),
            project: project.unwrap_or_else(Name::default_project),
            labels: Labels::default(),
            spec: spec.clone().into_inner(),
            // The node finds out what they mean. Here they only need a right.
            pins: (named.into_iter())
                .map(|name| (name, UNKNOWN_IMAGE))
                .collect(),
        };
        let mut uses = self.needs(&create, &spec, &[self.me()]).await?.uses;
        if names_user_data || !new.same_credentials(current) {
            uses.push((Privilege::VmCredentials, target.clone()));
        }
        if new.newly_nested(current) {
            uses.push((Privilege::VmNest, target.clone()));
        }
        if spec.reach() == Some(Reach::All) {
            // For the node, which asks about the VM and not about the networks of its project.
            uses.push((Privilege::NetworkExpose, target.clone()));
        }
        let for_end = settings::needed_for_end(current, new);
        uses.extend(for_end.map(|privilege| (privilege, target.clone())));
        let permit = self.permit(target, Also::uses(&uses)).await;
        // Whoever writes back what a look has shown does not know that something is missing.
        if has_user_data(current)
            && !has_user_data(new)
            && !self.has(Privilege::VmCredentials, target)
        {
            let hint = "this would remove user data that you may not see; to keep it, use a PATCH that \
                        does not name it";
            return permit.map_err(|problem| problem.with_hint(hint));
        }
        permit
    }

    /// Runs `apply` for the version of the VM that was looked at, so nobody can change in between
    /// what the decision depends on.
    async fn change<F, Fut>(
        &self,
        options: WriteOptions,
        change: SpecChange<'_>,
        apply: F,
    ) -> Result<Applied<Vm>, Problem>
    where
        F: Fn(Permit, WriteOptions) -> Fut,
        Fut: Future<Output = Result<Applied<Vm>, Problem>>,
    {
        for attempt in 1.. {
            let current = self.current().await?;
            let permit = if options.release {
                self.permit_found().await?
            } else {
                let stored = settings::of_vm(&current)?;
                let here = settings::Here::now(self.deps())?;
                let found = self.found()?;
                let project = found.its_project();
                let project = project.ok_or_else(|| internal("a VM without a project"))?;
                let (levels, owner) = (here.levels_of(&project), found.chain.as_ref());
                let new = settings::changed(&stored, change, owner, &levels)?;
                self.permit_change(&stored.spec, &new.spec, names_user_data(change))
                    .await?
            };
            // The caller may expect a version that comes only after this decision.
            options.check_version(Some(&current.metadata.resource_version))?;
            let seen = WriteOptions {
                if_match: Some(current.metadata.resource_version),
                ..options.clone()
            };
            match apply(permit, seen).await {
                Err(problem)
                    if problem.code == ProblemCode::PreconditionFailed
                        && options.if_match.is_none()
                        && attempt < ATTEMPTS => {}
                result => {
                    let Applied { changed, object } = result?;
                    let object = redacted(self, object, self.found()?);
                    return Ok(Applied { changed, object });
                }
            }
        }
        Err(internal("no attempt was made"))
    }
}

fn names_user_data(change: SpecChange<'_>) -> bool {
    match change {
        SpecChange::Put(spec) | SpecChange::Declared(spec) => {
            let cloud_init = spec.cloud_init.as_ref();
            cloud_init.is_some_and(|cloud_init| cloud_init.user_data.is_some())
        }
        SpecChange::Patch(patch) => patch.pointer("/cloudInit/userData").is_some(),
    }
}

async fn put(call: Call, _: VmPath, query: PutQuery, vm: PutVm) -> Result<Applied<Vm>, Problem> {
    if !query.release {
        validated(&vm)?;
    }
    call.screen(call.found()?).await?;
    let options = call.put_options(&query)?;
    let vms = call.deps().late.vms()?;
    let apply = |permit: Permit, options| {
        let (vms, vm) = (vms.clone(), vm.clone());
        async move { vms.put(&permit, vm, options).await }
    };
    let change = settings::put(&vm.spec, &options);
    call.change(options, change, apply).await
}

async fn patch(
    call: Call,
    _: VmPath,
    query: PutQuery,
    patch: PatchVm,
) -> Result<Applied<Vm>, Problem> {
    if !query.release {
        validated(&patch)?;
    }
    // Even what is wrong with a change tells about the VM.
    call.screen(call.found()?).await?;
    let options = call.put_options(&query)?;
    let vms = call.deps().late.vms()?;
    if patch.switch_backend.is_some() {
        let target = call.found()?;
        let uses = [
            (Privilege::VmPower, target.clone()),
            (Privilege::VmCredentials, target.clone()),
        ];
        let permit = call.permit(target, Also::uses(&uses)).await?;
        let Applied { changed, object } = vms.patch(&permit, patch, options).await?;
        return Ok(Applied {
            changed,
            object: redacted(&call, object, target),
        });
    }
    let apply = |permit: Permit, options| {
        let (vms, patch) = (vms.clone(), patch.clone());
        async move { vms.patch(&permit, patch, options).await }
    };
    let nothing = json!({});
    let change = SpecChange::Patch(patch.spec.as_ref().unwrap_or(&nothing));
    call.change(options, change, apply).await
}

async fn rename(call: Call, _: VmPath, _: ProjectQuery, new: RenameVm) -> Result<Vm, Problem> {
    let found = call.found()?;
    let project = found.project.clone().unwrap_or_else(Name::default_project);
    let uses = [(
        Privilege::VmCreate,
        Target::new_vm(project.clone(), call.me()),
    )];
    let permit = call.permit(found, Also::uses(&uses)).await?;
    let (vm, caller) = (permit.vm_id()?, call.principal()?);
    let fleet = call.deps().late.fleet()?;
    (fleet.check_free(&new.name, &project, vm, caller)).await?;
    let vm = call.deps().late.vms()?.rename(&permit, new.name).await?;
    Ok(redacted(&call, vm, permit.target()))
}

async fn clone(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    mut clone: CloneVm,
) -> Result<VmCreated, Problem> {
    validated(&clone)?;
    call.screen(call.found()?).await?;
    let now = call.deps().clock.now();
    clone
        .id
        .get_or_insert_with(|| VmId::new(now, rand::random()));
    for _ in 1..ATTEMPTS {
        match copy(&call, clone.clone()).await {
            Err(problem) if problem.code == ProblemCode::PreconditionFailed => {}
            result => return result,
        }
    }
    copy(&call, clone).await
}

/// Fails if somebody changes the VM after it was decided whether the caller may have a copy.
async fn copy(call: &Call, clone: CloneVm) -> Result<VmCreated, Problem> {
    let source = call.found()?;
    let current = call.current().await?;
    let project = (clone.project.clone()).or_else(|| source.project.clone());
    let project = project.unwrap_or_else(Name::default_project);
    let copied = settings::of_vm(&current)?.for_clone();
    let copy = CreateVm {
        id: None,
        name: clone.name.clone(),
        project: project.clone(),
        labels: Labels::default(),
        spec: copied.spec.clone().into_inner(),
        pins: (current.spec.image_names())
            .map(|name| (name.clone(), UNKNOWN_IMAGE))
            .collect(),
    };
    let needs = call.needs(&copy, &copied.spec, &[call.me()]).await?;
    let mut uses = needs.uses;
    // The copy takes its data and its node from the source, and not from what the source was made of
    // and how its node was chosen.
    uses.retain(|(privilege, _)| {
        !matches!(
            privilege,
            Privilege::ImageUse | Privilege::VolumeUse | Privilege::NodeTarget
        )
    });
    uses.push((Privilege::VmConfigure, source.clone()));
    uses.push((Privilege::VmCredentials, source.clone()));
    let target = Target::new_vm(project, call.me());
    uses.push((Privilege::VmCreate, target.clone()));
    let permit = call.permit(source, Also::uses(&uses)).await?;
    let labels = clone.labels.clone();
    let vms = call.deps().late.vms()?;
    let created = vms.clone_vm(&permit, clone, &current.metadata.resource_version);
    let created = created.await?;
    Ok(call.made(&target, created, labels, copy.spec))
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
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.vms()?.operation(&permit).await
}

async fn snapshots(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    _: NoBody,
) -> Result<roost_api::VmSnapshots, Problem> {
    let permit = call.permit_found().await?;
    call.deps().late.vms()?.snapshots(&permit).await
}

async fn snapshot(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    request: roost_api::SnapshotVm,
) -> Result<Operation, Problem> {
    let target = call.found()?;
    call.screen(target).await?;
    let current = call.current().await?;
    let mut uses = Vec::new();
    for privilege in call.spec.uses() {
        if privilege == Privilege::StorageUse {
            let spec = settings::of_vm(&current)?.spec;
            let mut pools: BTreeSet<_> = spec
                .disks
                .values()
                .map(|disk| disk.storage.clone())
                .collect();
            if spec.firmware.kind == roost_spec::FirmwareKind::Uefi {
                pools.insert(Name::default_storage());
            }
            let nodes = call.deps().late.fleet()?.node_facts();
            uses.extend(
                pools
                    .into_iter()
                    .map(|pool| (privilege, Target::storage(pool, call.me(), &nodes))),
            );
        } else {
            uses.push((privilege, target.clone()));
        }
    }
    let permit = call.permit(target, Also::uses(&uses)).await?;
    let options = call.write_options()?;
    if options.if_match.is_none() {
        return Err(Problem::new(
            ProblemCode::PreconditionFailed,
            "changing a snapshot requires If-Match with the VM's current resource version",
        ));
    }
    let seen = &current.metadata.resource_version;
    options.check_version(Some(seen))?;
    call.deps()
        .late
        .vms()?
        .snapshot(&permit, request, seen)
        .await
}
