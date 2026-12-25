use std::future::Future;

use berth_api::{
    Applied, CloneVm, CreateVm, DeleteVmQuery, List, ListQuery, NoBody, NoPath, Operation,
    OperationPath, OperationQuery, PatchVm, PowerQuery, Problem, ProblemCode, ProjectQuery,
    PutQuery, PutVm, Validate, Vm, VmCreated, VmPath, ops,
};
use berth_auth::{Denied, DenyCode, Permit, Privilege, Signed, Target};
use berth_fleet_core::VmRecord;
use berth_service::{DeleteOptions, PowerOptions, PowerVerb, UNKNOWN_IMAGE, WriteOptions};
use berth_spec::{PlacementSpec, VmSpec};
use berth_types::{Labels, Millis, Name, VmId};
use serde_json::Value;

use super::{
    call::{Also, Call, validated},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_LIST, list);
    routes.add(&ops::VM_GET, get);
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
    routes.add(&ops::VM_RESET, |call, _, query, _| {
        power(call, query, PowerVerb::Reset)
    });
    routes.add(&ops::VM_UNLOCK, unlock);
    routes.add(&ops::VM_CLONE, clone);
    routes.add(&ops::OPERATION_LIST, operations);
    routes.add(&ops::OPERATION_GET, operation);
}

/// User data often holds passwords, so whoever sees it can log in.
pub(super) fn redacted(call: &Call, vm: Vm, target: &Target) -> Vm {
    if call.has(Privilege::VmCredentials, target) {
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
    let permit = call.permit_found().await?;
    let options = DeleteOptions {
        power_off: query.force,
        keep_volumes: query.keep_volumes,
        write: call.delete_options(false, query.override_manager)?,
    };
    call.deps().late.vms()?.delete(&permit, options).await
}

async fn power(call: Call, query: PowerQuery, verb: PowerVerb) -> Result<Operation, Problem> {
    let permit = call.permit_found().await?;
    let options = PowerOptions {
        force: query.force,
        graceful: (query.timeout_seconds).map(|seconds| Millis(u64::from(seconds) * 1_000)),
    };
    call.deps().late.vms()?.power(&permit, verb, options).await
}

async fn unlock(call: Call, _: VmPath, _: ProjectQuery, _: NoBody) -> Result<Vm, Problem> {
    let permit = call.permit_shown().await?;
    let vm = call.deps().late.vms()?.unlock(&permit).await?;
    Ok(redacted(&call, vm, permit.target()))
}

/// What a change adds. Somebody who may use none of what a VM has can still change the rest.
fn added(current: &VmSpec, new: &VmSpec) -> VmSpec {
    let mut added = new.clone();
    (added.disks).retain(|name, disk| current.disks.get(name) != Some(disk));
    (added.nics).retain(|name, nic| current.nics.get(name) != Some(nic));
    if added.placement == current.placement {
        added.placement = PlacementSpec::default();
    }
    added
}

/// A JSON merge patch (RFC 7396).
fn merge(target: &mut Value, patch: Value) {
    let Value::Object(patch) = patch else {
        *target = patch;
        return;
    };
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    let Value::Object(target) = target else {
        return;
    };
    for (name, value) in patch {
        if value.is_null() {
            target.remove(&name);
        } else {
            merge(target.entry(name).or_insert(Value::Null), value);
        }
    }
}

impl Call {
    /// For an operation that answers with the VM.
    async fn permit_shown(&self) -> Result<Permit, Problem> {
        let target = self.found()?;
        let reads = [(Privilege::VmRead, target.clone())];
        self.permit(target, Also::uses(&reads)).await
    }

    /// Like [`Self::screen`], for a change. Even what is wrong with one tells about the VM.
    async fn screen_change(&self) -> Result<(), Problem> {
        let target = self.found()?;
        self.screen(target).await?;
        if self.has(Privilege::VmRead, target) {
            return Ok(());
        }
        self.permit_shown().await.map(drop)
    }

    async fn current(&self) -> Result<Vm, Problem> {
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
        current: &VmSpec,
        new: &VmSpec,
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
        let spec = added(current, new);
        let named: Vec<_> = spec.image_names().cloned().collect();
        let create = CreateVm {
            id: None,
            name: Name::root_disk(),
            project: project.unwrap_or_else(Name::default_project),
            labels: Labels::default(),
            spec,
            // The node finds out what they mean. Here they only need a right.
            pins: (named.into_iter())
                .map(|name| (name, UNKNOWN_IMAGE))
                .collect(),
        };
        let mut uses = self.needs(&create, &[self.me()]).await?.uses;
        if names_user_data || !new.same_credentials(current) {
            uses.push((Privilege::VmCredentials, target.clone()));
        }
        uses.push((Privilege::VmRead, target.clone()));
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
        names_user_data: bool,
        new: impl Fn(&Vm) -> Result<VmSpec, Problem>,
        apply: F,
    ) -> Result<Applied<Vm>, Problem>
    where
        F: Fn(Permit, WriteOptions) -> Fut,
        Fut: Future<Output = Result<Applied<Vm>, Problem>>,
    {
        const ATTEMPTS: u32 = 5;
        for attempt in 1.. {
            let current = self.current().await?;
            let permit = if options.release {
                self.permit_shown().await?
            } else {
                let new = new(&current)?;
                self.permit_change(&current.spec, &new, names_user_data)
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

async fn put(call: Call, _: VmPath, query: PutQuery, vm: PutVm) -> Result<Applied<Vm>, Problem> {
    if !query.release {
        validated(&vm)?;
    }
    call.screen_change().await?;
    let options = call.put_options(&query)?;
    let vms = call.deps().late.vms()?;
    let apply = |permit: Permit, options| {
        let (vms, vm) = (vms.clone(), vm.clone());
        async move { vms.put(&permit, vm, options).await }
    };
    let new = |_: &Vm| Ok(vm.spec.clone());
    call.change(options, has_user_data(&vm.spec), new, apply)
        .await
}

async fn patch(
    call: Call,
    _: VmPath,
    query: PutQuery,
    patch: PatchVm,
) -> Result<Applied<Vm>, Problem> {
    call.screen_change().await?;
    let options = call.put_options(&query)?;
    let patched = |current: &Vm| {
        let mut spec = serde_json::to_value(&current.spec).map_err(internal)?;
        if let Some(patch) = patch.spec.clone() {
            merge(&mut spec, patch);
        }
        let spec: VmSpec = serde_json::from_value(spec).map_err(invalid)?;
        let labels = patch.labels.clone();
        let vm = PutVm {
            labels: labels.unwrap_or_else(|| current.metadata.labels.clone()),
            spec,
        };
        vm.validate().map_err(Problem::unprocessable)?;
        Ok(vm.spec)
    };
    let vms = call.deps().late.vms()?;
    let apply = |permit: Permit, options| {
        let (vms, patch) = (vms.clone(), patch.clone());
        async move { vms.patch(&permit, patch, options).await }
    };
    let spec = patch.spec.as_ref();
    let names_user_data = spec.is_some_and(|spec| spec.pointer("/cloudInit/userData").is_some());
    call.change(options, names_user_data, patched, apply).await
}

async fn clone(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    mut clone: CloneVm,
) -> Result<VmCreated, Problem> {
    validated(&clone)?;
    call.screen(call.found()?).await?;
    let source = call.found()?;
    let current = call.current().await?;
    let project = (clone.project.clone()).or_else(|| source.project.clone());
    let project = project.unwrap_or_else(Name::default_project);
    let copy = CreateVm {
        id: None,
        name: clone.name.clone(),
        project: project.clone(),
        labels: Labels::default(),
        spec: current.spec.for_clone(),
        pins: (current.spec.image_names())
            .map(|name| (name.clone(), UNKNOWN_IMAGE))
            .collect(),
    };
    let needs = call.needs(&copy, &[call.me()]).await?;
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
    let now = call.deps().clock.now();
    clone
        .id
        .get_or_insert_with(|| VmId::new(now, rand::random()));
    let labels = clone.labels.clone();
    let created = call.deps().late.vms()?.clone_vm(&permit, clone).await?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn spec(json: Value) -> VmSpec {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_change_needs_rights_only_for_what_it_adds() {
        let current = spec(json!({
            "disks": { "root": { "source": { "image": "debian" } } },
            "nics": { "lan": {}, "web": { "forwards": {
                "http": { "guestPort": 80, "hostAddress": "0.0.0.0" },
            } } },
            "placement": { "target": { "node": "attic" } },
        }));
        let mut new = current.clone();
        new.cpu.vcpus = 8;
        let nothing = added(&current, &new);
        assert!(nothing.disks.is_empty() && nothing.nics.is_empty());
        assert_eq!(nothing.placement, PlacementSpec::default());

        // Another port on an interface that is open already is as good as a new interface.
        let mut json = serde_json::to_value(&current).unwrap();
        json["nics"]["web"]["forwards"]["ssh"] =
            json!({ "guestPort": 22, "hostAddress": "0.0.0.0" });
        let more = added(&current, &spec(json));
        assert_eq!(more.nics.len(), 1);
        assert_eq!(more.forwards().count(), 2);
    }

    #[test]
    fn a_patch_replaces_and_removes_and_leaves_the_rest() {
        let cases = [
            (
                json!({"a": 1, "b": {"c": 2, "d": 3}}),
                json!({"b": {"c": null}}),
                json!({"a": 1, "b": {"d": 3}}),
            ),
            (json!({"a": [1, 2]}), json!({"a": [3]}), json!({"a": [3]})),
            (
                json!({"a": 1}),
                json!({"a": {"b": null, "c": 1}}),
                json!({"a": {"c": 1}}),
            ),
            (json!({"a": 1}), json!(null), json!(null)),
        ];
        for (mut document, patch, expected) in cases {
            merge(&mut document, patch);
            assert_eq!(document, expected);
        }
    }
}
