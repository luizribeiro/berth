use std::future::Future;

use roost_api::{
    Applied, ChangeObject, CreateVm, PatchVm, Problem, ProblemCode, ProjectQuery, PutQuery, PutVm,
    RenameObject, RenameVm, SpecUse, Vm, VmPath, ops,
};
use roost_auth::{Denied, DenyCode, Permit, Privilege, Target};
use roost_service::{
    About as _, Facts, UNKNOWN_IMAGE, WriteOptions,
    settings::{self, SoonerEnd},
};
use roost_spec::{CompleteSpec, SpecChange, VmSpec};
use roost_types::{Labels, Name, Reach};
use serde_json::json;

use super::{
    super::{
        call::{Call, validated},
        routes::Routes,
    },
    ATTEMPTS, internal, redacted,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_PUT, put);
    routes.add(&ops::VM_PATCH, patch);
    routes.add(&ops::VM_RENAME, rename);
}

struct Change<'a> {
    vm: &'a Target,
    added: Vec<(SpecUse, Target)>,
    effects: Effects,
}

/// By default nothing, for a request that leaves the spec as it is.
#[derive(Default)]
struct Effects {
    switches_backend: bool,
    changes_credentials: bool,
    nests: bool,
    /// The node looks for this right on the VM, and `added` has it on the network of the project.
    opens_host: bool,
    end: Option<SoonerEnd>,
}

impl Facts for Change<'_> {
    type Object = ChangeObject;

    fn touched(&self, object: ChangeObject) -> Result<Vec<Target>, Problem> {
        let effects = &self.effects;
        let (is_deleted, is_stopped) = match effects.end {
            Some(SoonerEnd::Deleted) => (true, false),
            Some(SoonerEnd::Stopped) => (false, true),
            None => (false, false),
        };
        let is_touched = match object {
            ChangeObject::Switched => effects.switches_backend,
            ChangeObject::Entered => effects.changes_credentials,
            ChangeObject::Nested => effects.nests,
            ChangeObject::Opened => effects.opens_host,
            ChangeObject::Deleted => is_deleted,
            ChangeObject::Stopped => is_stopped,
        };
        Ok(is_touched.then(|| self.vm.clone()).into_iter().collect())
    }

    fn named(&self) -> Option<&[(SpecUse, Target)]> {
        Some(&self.added)
    }
}

struct Renamed(Target);

impl Facts for Renamed {
    type Object = RenameObject;

    fn touched(&self, object: RenameObject) -> Result<Vec<Target>, Problem> {
        match object {
            RenameObject::Project => Ok(vec![self.0.clone()]),
        }
    }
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
        let change = Change {
            vm: target,
            added: needs.uses,
            effects: Effects {
                switches_backend: false,
                changes_credentials: names_user_data || !new.same_credentials(current),
                nests: new.newly_nested(current),
                opens_host: spec.reach() == Some(Reach::All),
                end: settings::sooner_end(current, new),
            },
        };
        let permit = self.permit_with(target, &change).await;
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
                let vm = self.found()?;
                let released = Change {
                    vm,
                    added: Vec::new(),
                    effects: Effects::default(),
                };
                self.permit_with(vm, &released).await?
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
        let switch = Change {
            vm: target,
            added: Vec::new(),
            effects: Effects {
                switches_backend: true,
                ..Effects::default()
            },
        };
        let permit = call.permit_with(target, &switch).await?;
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
    let renamed = Renamed(Target::new_vm(project.clone(), call.me()));
    let permit = call.permit_with(found, &renamed).await?;
    let (vm, caller) = (permit.vm_id()?, call.principal()?);
    let fleet = call.deps().late.fleet()?;
    (fleet.check_free(&new.name, &project, vm, caller)).await?;
    let vm = call.deps().late.vms()?.rename(&permit, new.name).await?;
    Ok(redacted(&call, vm, permit.target()))
}
