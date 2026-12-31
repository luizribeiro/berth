//! Backups, the keys that open them, and VMs that come out of them.

use roost_api::{
    Applied, Backup, BackupKey, BackupKeySpec, BackupObject, BackupPath, BackupQuery, BackupVm,
    CopyObject, CreateVm, DeleteQuery, List, ListQuery, NamePath, NoBody, NoPath, NoQuery,
    OpenedBackup, Operation, Problem, ProblemCode, ProjectQuery, PutQuery, PutRequest,
    RestoreBackup, RestoreVm, UnreachableNode, VmCreated, VmPath, ops,
};
use roost_auth::{NodeRef, PolicyKind, Privilege, Target};
use roost_service::when;
use roost_types::{BackupId, Name, NodeId, UnixMillis, VmId};

use super::{
    call::Call,
    routes::{Routes, Unchecked},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VM_BACKUP, make);
    routes.add(&ops::VM_RESTORE, restore_over);
    routes.add(&ops::BACKUP_LIST, list);
    routes.add(&ops::BACKUP_OPEN, open);
    routes.add_late(&ops::BACKUP_RESTORE, restore_beside);
    routes.add(&ops::BACKUP_DELETE, delete);
    routes.add(&ops::BACKUP_KEY_LIST, keys);
    routes.add(&ops::BACKUP_KEY_GET, key);
    routes.add_releasable(&ops::BACKUP_KEY_PUT, put_key);
    routes.add(&ops::BACKUP_KEY_DELETE, delete_key);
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
    let vm = call.found()?;
    // Without `..`, so that somebody decides whether a new field names an object.
    let BackupVm {
        // A directory of the node, which takes no right of its own.
        root: _,
        stop,
        graceful_seconds: _,
        same_disk: _,
    } = backup;
    let facts = |BackupObject::Stopped| Ok(when(stop, vm));
    let permit = call.permit_with(vm, &facts).await?;
    call.deps().late.vms()?.back_up(&permit, backup).await
}

async fn restore_over(
    call: Call,
    _: VmPath,
    _: ProjectQuery,
    restore: RestoreVm,
) -> Result<Operation, Problem> {
    let permit = call.permit_found().await?;
    let RestoreVm { backup, access } = restore;
    let backup = call.backup(backup).await?;
    let opens = ops::BACKUP_OPEN.spec;
    let opens = call.permit_for(opens, &backup, &()).await?;
    let vms = call.deps().late.vms()?;
    vms.restore_over(&permit, &opens, access).await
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
    let permit = call.permit(&target).await?;
    call.deps().late.backups()?.open(&permit).await
}

async fn delete(call: Call, path: BackupPath, _: NoQuery, _: NoBody) -> Result<NoBody, Problem> {
    let target = call.backup(path.backup).await?;
    let permit = call.permit(&target).await?;
    call.deps().late.backups()?.delete(&permit).await?;
    Ok(NoBody)
}

async fn restore_beside(
    call: Call,
    path: BackupPath,
    _: NoQuery,
    restore: Unchecked<RestoreBackup>,
) -> Result<VmCreated, Problem> {
    let source = call.backup(path.backup).await?;
    call.screen(&source).await?;
    let mut restore = restore.checked()?;
    // The original may have a hard end of more than 90 days, from before there was a limit, and its
    // backup is of no use to somebody who is refused for that.
    restore.spec = restore.spec.for_clone();
    let now = call.deps().clock.now();
    let id = *restore
        .id
        .get_or_insert_with(|| VmId::new(now, rand::random()));
    // Without `..`, so that somebody decides whether a new field names an object.
    let RestoreBackup {
        name,
        project,
        labels,
        spec,
        id: _,
        identity: _,
        access: _,
    } = &restore;
    let copy = CreateVm {
        id: Some(id),
        name: name.clone(),
        project: project.clone(),
        labels: labels.clone(),
        spec: spec.clone(),
        pins: std::collections::BTreeMap::new(),
    };
    let completed = call.completed(&copy).await?;
    let needs = call.needs(&copy, &completed.spec, &[call.me()]).await?;
    let vm = Target::new_vm(project.clone(), call.me());
    let facts = (needs.uses, |CopyObject::Project| Ok(vec![vm.clone()]));
    let permit = call.permit_with(&source, &facts).await?;
    let late = &call.deps().late;
    let labels = labels.clone();
    let created = late.vms()?.restore_beside(&permit, restore).await?;
    Ok(call.made(&vm, created, labels, copy.spec))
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
    call.permit(&target).await?;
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
    let (_, target) = call.backup_key(&path.name).await?;
    let permit = call.permit(&target).await?;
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
    let permit = call.permit(&target).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    let access = call.deps().late.access()?;
    (access.delete_backup_key(&permit, &path.name, options)).await?;
    Ok(NoBody)
}
