//! Backups, the keys that open them, and VMs that come out of them.

use berth_api::{
    Applied, Backup, BackupKey, BackupKeySpec, BackupPath, BackupQuery, BackupVm, CreateVm,
    DeleteQuery, List, ListQuery, NamePath, NoBody, NoPath, NoQuery, OpenedBackup, Operation,
    Problem, ProblemCode, ProjectQuery, PutQuery, PutRequest, RestoreBackup, RestoreVm,
    UnreachableNode, VmCreated, VmPath, ops,
};
use berth_auth::{NodeRef, PolicyKind, Privilege, Target};
use berth_types::{BackupId, Name, NodeId, UnixMillis, VmId, VmRef};

use super::{
    call::{Also, Call, validated},
    resolve::target_of,
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_BACKUP, make);
    routes.add(&ops::VM_RESTORE, restore_over);
    routes.add(&ops::BACKUP_LIST, list);
    routes.add(&ops::BACKUP_OPEN, open);
    routes.add(&ops::BACKUP_RESTORE, restore_beside);
    routes.add(&ops::BACKUP_DELETE, delete);
    routes.add(&ops::BACKUP_KEY_LIST, keys);
    routes.add(&ops::BACKUP_KEY_GET, key);
    routes.add(&ops::BACKUP_KEY_PUT, put_key);
    routes.add(&ops::BACKUP_KEY_DELETE, delete_key);
}

fn conflict(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

impl Call {
    /// The node that a path about a backup names. Whoever may not read nodes learns nothing from a
    /// name; the id comes with the backup.
    pub(super) async fn backup_node(&self) -> Result<NodeId, Problem> {
        let path: BackupPath = self.path()?;
        let nodes = self.deps().late.fleet()?.node_facts();
        let found = match &path.node {
            NodeRef::Id(id) => nodes.get(id),
            NodeRef::Name(name) => (nodes.values())
                .find(|facts| facts.name == *name)
                .filter(|facts| self.has(Privilege::NodeRead, &Target::node(facts.id, &nodes))),
        };
        match found {
            Some(facts) => Ok(facts.id),
            None => {
                let problem = Problem::new(ProblemCode::NotFound, "there is no such node");
                Err(self.hide(problem, &self.missing_backup(path.backup)).await)
            }
        }
    }

    /// Nobody knows of which VM it would be, so only rights on everything cover it.
    fn missing_backup(&self, backup: BackupId) -> Target {
        let nobody = VmId::new(UnixMillis(0), [0; 10]);
        Target::backup(backup, nobody, self.me(), None)
    }

    async fn backup(&self, backup: BackupId) -> Result<Target, Problem> {
        match self.deps().late.backups()?.target(backup).await {
            Ok(target) => Ok(target),
            Err(problem) => Err(self.hide(problem, &self.missing_backup(backup)).await),
        }
    }

    /// The key as it is, and what the change is about.
    pub(super) async fn backup_key(
        &self,
        name: &Name,
    ) -> Result<(Option<BackupKey>, Target), Problem> {
        let access = self.deps().late.access()?;
        let keys = access.backup_keys(self.principal()?).await?;
        let key = keys.into_iter().find(|key| key.metadata.name == *name);
        let mut target = Target::fleet();
        target.managed_by = (key.as_ref()).and_then(|key| key.metadata.managed_by.clone());
        Ok((key, target))
    }
}

async fn make(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    backup: BackupVm,
) -> Result<Operation, Problem> {
    validated(&backup)?;
    let vm = call.found()?;
    let mut uses = Vec::new();
    if backup.stop {
        uses.push((Privilege::VmPower, vm.clone()));
    }
    let permit = call.permit(vm, Also::uses(&uses)).await?;
    call.deps().late.vms()?.back_up(&permit, backup).await
}

async fn restore_over(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    restore: RestoreVm,
) -> Result<Operation, Problem> {
    validated(&restore)?;
    let vm = call.found()?;
    let uses = [
        (Privilege::VmConfigure, vm.clone()),
        // Whoever could log in then can log in again.
        (Privilege::VmCredentials, vm.clone()),
    ];
    let permit = call.permit(vm, Also::uses(&uses)).await?;
    let backup = call.backup(restore.backup).await?;
    let opens = ops::BACKUP_OPEN.spec;
    let opens = call.permit_for(opens, &backup, Also::NOTHING).await?;
    let vms = call.deps().late.vms()?;
    vms.restore_over(&permit, &opens, restore.access).await
}

async fn list(
    call: Call,
    _: NoPath,
    query: BackupQuery,
    _: NoBody,
) -> Result<List<Backup>, Problem> {
    call.audit_list().await?;
    let (roster, me) = (call.roster()?, call.me());
    let (backups, problems) = call.deps().late.backups()?.list().await?;
    let mut items: Vec<_> = (backups.into_iter())
        .filter(|backup| query.project.is_none() || backup.project == query.project)
        .filter(|backup| query.vm.is_none_or(|vm| backup.vm == vm))
        .filter(|backup| {
            let project = backup.project.as_ref();
            let project =
                project.and_then(|project| roster.policy().unique(PolicyKind::Project, project));
            call.may(&Target::backup(backup.id, backup.vm, me, project))
        })
        .collect();
    let is_from = |backup: &Backup, node| backup.node == node;
    let mut unreachable = call.ask_others(query.local, &mut items, is_from).await?;
    let nodes = call.deps().late.fleet()?.node_facts();
    if call.has(Privilege::NodeRead, &Target::node(me, &nodes))
        && let Some(facts) = nodes.get(&me)
    {
        // Backups that nobody can read now are not backups that do not exist.
        unreachable.extend(problems.into_iter().map(|reason| UnreachableNode {
            id: me,
            name: facts.name.clone(),
            reason,
        }));
    }
    Ok(List { items, unreachable })
}

async fn open(
    call: Call,
    path: BackupPath,
    _: NoQuery,
    _: NoBody,
) -> Result<OpenedBackup, Problem> {
    let target = call.backup(path.backup).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.backups()?.open(&permit).await
}

async fn delete(call: Call, path: BackupPath, _: NoQuery, _: NoBody) -> Result<NoBody, Problem> {
    let target = call.backup(path.backup).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.backups()?.delete(&permit).await?;
    Ok(NoBody)
}

async fn restore_beside(
    call: Call,
    path: BackupPath,
    _: NoQuery,
    mut restore: RestoreBackup,
) -> Result<VmCreated, Problem> {
    let source = call.backup(path.backup).await?;
    call.screen(&source).await?;
    validated(&restore)?;
    let now = call.deps().clock.now();
    let id = *restore
        .id
        .get_or_insert_with(|| VmId::new(now, rand::random()));
    let copy = CreateVm {
        id: Some(id),
        name: restore.name.clone(),
        project: restore.project.clone(),
        labels: restore.labels.clone(),
        spec: restore.spec.clone(),
        pins: std::collections::BTreeMap::new(),
    };
    let completed = call.completed(&copy).await?;
    let needs = call.needs(&copy, &completed.spec, &[call.me()]).await?;
    let target = Target::new_vm(restore.project.clone(), call.me());
    let mut uses = needs.uses;
    // Whoever has a copy of a VM sees everything on its disks, and can let others into it.
    uses.push((Privilege::VmConfigure, source.clone()));
    uses.push((Privilege::VmCredentials, source.clone()));
    uses.push((Privilege::VmCreate, target.clone()));
    let permit = call.permit(&source, Also::uses(&uses)).await?;
    let late = &call.deps().late;
    if restore.same_identity {
        let vm = source_vm(&source)?;
        match late.fleet()?.locate(&vm, &restore.project).await {
            Err(problem) if problem.code == ProblemCode::NotFound => {}
            Ok(record) => {
                let record = call.record(&record)?;
                let there = if call.has(Privilege::VmRead, &target_of(&record)) {
                    format!("the VM {} still exists", record.name)
                } else {
                    "the VM still exists".to_owned()
                };
                let hint = "restore it without the identity, which makes a new one";
                let detail = format!("{there}, and no two guests may have the same identity");
                return Err(conflict(detail).with_hint(hint));
            }
            Err(problem) => {
                let hint = "the VM may run on a node that does not answer; if that node is gone for \
                            good, take it out of the fleet with `berth node remove`";
                return Err(problem.with_hint(hint));
            }
        }
    }
    let labels = restore.labels.clone();
    let created = late.vms()?.restore_beside(&permit, restore).await?;
    Ok(call.made(&target, created, labels, copy.spec))
}

fn source_vm(backup: &Target) -> Result<VmRef, Problem> {
    match &backup.own {
        berth_auth::ScopePath::Vm(vm) => Ok(VmRef::Id(*vm)),
        _ => Err(conflict("nobody knows of which VM the backup is")),
    }
}

async fn keys(call: Call, _: NoPath, _: ListQuery, _: NoBody) -> Result<List<BackupKey>, Problem> {
    call.audit_list().await?;
    let access = call.deps().late.access()?;
    let mut items = access.backup_keys(call.principal()?).await?;
    items.retain(|_| call.may(&Target::fleet()));
    let unreachable = Vec::new();
    Ok(List { items, unreachable })
}

async fn key(call: Call, path: NamePath, _: NoQuery, _: NoBody) -> Result<BackupKey, Problem> {
    let (key, target) = call.backup_key(&path.name).await?;
    call.permit(&target, Also::NOTHING).await?;
    key.ok_or_else(|| {
        let detail = format!("there is no recovery key {}", path.name);
        Problem::new(ProblemCode::NotFound, detail)
    })
}

async fn put_key(
    call: Call,
    path: NamePath,
    query: PutQuery,
    key: PutRequest<BackupKeySpec>,
) -> Result<Applied<BackupKey>, Problem> {
    if !query.release {
        validated(&key)?;
    }
    let (_, target) = call.backup_key(&path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.put_options(&query)?;
    let access = call.deps().late.access()?;
    (access.put_backup_key(&permit, path.name, key, options)).await
}

async fn delete_key(
    call: Call,
    path: NamePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let (_, target) = call.backup_key(&path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    let access = call.deps().late.access()?;
    (access.delete_backup_key(&permit, &path.name, options)).await?;
    Ok(NoBody)
}
