use roost_api::{
    CloneVm, CopyObject, CreateVm, Problem, ProblemCode, ProjectQuery, SpecUse, VmCreated, VmPath,
    ops,
};
use roost_auth::Target;
use roost_service::{Facts, UNKNOWN_IMAGE, settings};
use roost_types::{Labels, Name, VmId};

use super::{
    super::{
        call::{Call, validated},
        routes::Routes,
    },
    ATTEMPTS,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_CLONE, clone);
}

/// A new VM with the disks of another one, or of a backup.
pub struct Copied {
    pub named: Vec<(SpecUse, Target)>,
    pub vm: Target,
}

impl Facts for Copied {
    type Object = CopyObject;

    fn touched(&self, object: CopyObject) -> Result<Vec<Target>, Problem> {
        match object {
            CopyObject::Project => Ok(vec![self.vm.clone()]),
        }
    }

    fn named(&self) -> Option<&[(SpecUse, Target)]> {
        Some(&self.named)
    }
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
    let completed = settings::of_vm(&current)?.for_clone();
    let copy = CreateVm {
        id: None,
        name: clone.name.clone(),
        project: project.clone(),
        labels: Labels::default(),
        spec: completed.spec.clone().into_inner(),
        pins: (current.spec.image_names())
            .map(|name| (name.clone(), UNKNOWN_IMAGE))
            .collect(),
    };
    let needs = call.needs(&copy, &completed.spec, &[call.me()]).await?;
    let copied = Copied {
        named: needs.uses,
        vm: Target::new_vm(project, call.me()),
    };
    let permit = call.permit_with(source, &copied).await?;
    let labels = clone.labels.clone();
    let vms = call.deps().late.vms()?;
    let created = vms.clone_vm(&permit, clone, &current.metadata.resource_version);
    let created = created.await?;
    Ok(call.made(&copied.vm, created, labels, copy.spec))
}
