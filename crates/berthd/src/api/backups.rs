//! The keys that open backups.

use berth_api::{
    Applied, BackupKey, BackupKeySpec, DeleteQuery, List, ListQuery, NamePath, NoBody, NoPath,
    NoQuery, Problem, ProblemCode, PutQuery, PutRequest, ops,
};
use berth_auth::Target;
use berth_types::Name;

use super::{
    call::{Also, Call, validated},
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::BACKUP_KEY_LIST, keys);
    routes.add(&ops::BACKUP_KEY_GET, key);
    routes.add(&ops::BACKUP_KEY_PUT, put_key);
    routes.add(&ops::BACKUP_KEY_DELETE, delete_key);
}

impl Call {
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
