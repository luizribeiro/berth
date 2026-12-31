use roost_api::{
    CloneVm, CopyObject, CreateVm, Problem, ProblemCode, ProjectQuery, VmCreated, VmPath, ops,
};
use roost_auth::Target;
use roost_service::{UNKNOWN_IMAGE, settings};
use roost_types::{Labels, Name, VmId};

use super::{
    super::{call::Call, routes::Routes},
    ATTEMPTS,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_CLONE, clone);
}

async fn clone(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    mut clone: CloneVm,
) -> Result<VmCreated, Problem> {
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
    // Without `..`, so that somebody decides whether a new field names an object.
    let CloneVm {
        name,
        project,
        labels,
        persistent,
        id: _,
    } = &clone;
    let project = (project.clone()).or_else(|| source.project.clone());
    let project = project.unwrap_or_else(Name::default_project);
    // The copy comes to this node, whose limits hold as well.
    let here = settings::Here::now(call.deps())?;
    let levels = here.levels(&project);
    let completed = settings::copied(&settings::of_vm(&current)?, *persistent, &levels)?;
    let copy = CreateVm {
        id: None,
        name: name.clone(),
        project: project.clone(),
        labels: Labels::default(),
        spec: completed.spec.clone().into_inner(),
        pins: (current.spec.image_names())
            .map(|name| (name.clone(), UNKNOWN_IMAGE))
            .collect(),
    };
    let needs = call.needs(&copy, &completed.spec, &[call.me()]).await?;
    let vm = Target::new_vm(project, call.me());
    let facts = (needs.uses, |CopyObject::Project| Ok(vec![vm.clone()]));
    let permit = call.permit_with(source, &facts).await?;
    let labels = labels.clone();
    let vms = call.deps().late.vms()?;
    let created = vms.clone_vm(&permit, clone, &current.metadata.resource_version);
    let created = created.await?;
    Ok(call.made(&vm, created, labels, copy.spec))
}
