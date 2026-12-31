use std::future::Future;

use roost_api::{
    Applied, ChangeObject, CreateVm, PatchVm, Problem, ProblemCode, ProjectQuery, PutQuery, PutVm,
    RenameObject, RenameVm, Vm, VmPath, ops,
};
use roost_auth::{Denied, DenyCode, Permit, Privilege, Target};
use roost_service::{
    About as _, SpecTargets, UNKNOWN_IMAGE, WriteOptions,
    settings::{self, SoonerEnd},
    when,
};
use roost_spec::{CompleteSpec, SpecChange, VmSpec};
use roost_types::{Labels, Name, Reach};
use serde_json::json;

use super::{
    super::{call::Call, routes::Routes},
    ATTEMPTS, internal, redacted,
};

pub fn add(routes: &mut Routes) {
    routes.add_releasable(&ops::VM_PUT, put);
    routes.add_releasable(&ops::VM_PATCH, patch);
    routes.add(&ops::VM_RENAME, rename);
}

fn has_user_data(spec: &VmSpec) -> bool {
    let cloud_init = spec.cloud_init.as_ref();
    cloud_init.is_some_and(|cloud_init| cloud_init.user_data.is_some())
}

impl Call {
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
        let needs = self.needs(&create, &spec, &[self.me()]).await?;
        let ends = settings::sooner_ends(current, new);
        let objects = |object| {
            let is_touched = match object {
                ChangeObject::Switched => false,
                ChangeObject::Entered => names_user_data || !new.same_credentials(current),
                ChangeObject::Nested => new.newly_nested(current),
                ChangeObject::Persistent => new.newly_persistent(current),
                // The node looks for this right on the VM, and the spec names the network.
                ChangeObject::Opened => spec.reach() == Some(Reach::All),
                ChangeObject::Deleted => ends.contains(&SoonerEnd::Deleted),
                ChangeObject::Stopped => ends.contains(&SoonerEnd::Stopped),
            };
            Ok(when(is_touched, target))
        };
        let permit = self.permit_with(target, &(needs.uses, objects)).await;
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
                // It leaves the spec as it is.
                let objects = |object| match object {
                    ChangeObject::Switched
                    | ChangeObject::Entered
                    | ChangeObject::Nested
                    | ChangeObject::Persistent
                    | ChangeObject::Opened
                    | ChangeObject::Deleted
                    | ChangeObject::Stopped => Ok(Vec::new()),
                };
                let facts = (SpecTargets::nothing_named(), objects);
                self.permit_with(self.found()?, &facts).await?
            } else {
                let stored = settings::of_vm(&current)?;
                let here = settings::Here::now(self.deps())?;
                let found = self.found()?;
                let project = found.its_project();
                let project = project.ok_or_else(|| internal("a VM without a project"))?;
                let (levels, owner) = (here.levels_of(&project), found.chain.as_ref());
                let age = settings::age(current.metadata.created_at, self.deps().clock.now());
                let new = settings::changed(&stored, change, owner, &levels, age)?;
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
    // Even what is wrong with a change tells about the VM.
    call.screen(call.found()?).await?;
    let options = call.put_options(&query)?;
    let vms = call.deps().late.vms()?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let PatchVm {
        switch_backend,
        spec,
        labels: _,
    } = &patch;
    if switch_backend.is_some() {
        let target = call.found()?;
        let objects = |object| {
            Ok(match object {
                ChangeObject::Switched => vec![target.clone()],
                ChangeObject::Entered
                | ChangeObject::Nested
                | ChangeObject::Persistent
                | ChangeObject::Opened
                | ChangeObject::Deleted
                | ChangeObject::Stopped => Vec::new(),
            })
        };
        let facts = (SpecTargets::nothing_named(), objects);
        let permit = call.permit_with(target, &facts).await?;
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
    let change = SpecChange::Patch(spec.as_ref().unwrap_or(&nothing));
    call.change(options, change, apply).await
}

async fn rename(call: Call, _: VmPath, _: ProjectQuery, new: RenameVm) -> Result<Vm, Problem> {
    let found = call.found()?;
    let project = found.project.clone().unwrap_or_else(Name::default_project);
    let renamed = Target::new_vm(project.clone(), call.me());
    let facts = |RenameObject::Project| Ok(vec![renamed.clone()]);
    let permit = call.permit_with(found, &facts).await?;
    let (vm, caller) = (permit.vm_id()?, call.principal()?);
    let fleet = call.deps().late.fleet()?;
    (fleet.check_free(&new.name, &project, vm, caller)).await?;
    let vm = call.deps().late.vms()?.rename(&permit, new.name).await?;
    Ok(redacted(&call, vm, permit.target()))
}
