//! Projects, users, groups, roles, ACL entries, tokens, devices and grants. They differ in their
//! types and in nothing else.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use berth_api::{
    AclEntry, Applied, AuditQuery, AuditRecord, BoundVm, DeleteQuery, Device, DeviceStatus,
    EffectiveAccess, EffectiveQuery, FleetSettingsObject, Grant, GrantStatus, Group, KeyPath, Kind,
    List, ListQuery, Metadata, NamePath, NoBody, NoPath, NoQuery, NoStatus, Problem, ProblemCode,
    Project, PutKey, PutQuery, PutRequest, Resource, RevokeQuery, RevokedKey, Role, RoleStatus,
    Token, TokenStatus, User, Validate, ops,
};
use berth_auth::{
    AclSpec, BuiltinRole, Creator, Denied, DenyCode, DeviceSpec, FleetSettings, GrantResolved,
    GrantSpec, GroupSpec, ObjectRef, PolicyKind, PolicySpec, Privilege, ProjectSpec, RoleSpec,
    ScopePath, Signed, Subject, Target, TargetKind, TokenSpec, UserSpec, effective_of,
};
use berth_fleet_core::KeyBinding;
use berth_service::NamedPolicy;
use berth_types::{Labels, Name, NodeId, VmId, VmRef};
use futures_util::StreamExt as _;
use tokio::time::{Instant, timeout_at};

use super::{
    call::{Also, Call, validated},
    resolve::target_of as target_of_vm,
    routes::{Routes, invalid},
    vms::internal,
};

/// How long the nodes of all bound VMs may take to say what the VMs are called.
const NAMES: Duration = Duration::from_secs(2);
const NAMES_AT_ONCE: usize = 32;

/// The resource of one kind of policy object.
trait Declared: Send + Sized + 'static {
    type Body: Validate + Send + 'static;

    const KIND: PolicyKind;

    fn read(body: Self::Body) -> (Labels, PolicySpec, Option<Signed<KeyBinding>>);
    /// `None` if the service returned another kind than it was asked for.
    fn show(object: NamedPolicy) -> Option<Self>;
}

fn resource<S, T>(kind: Kind, object: &NamedPolicy, spec: S, status: T) -> Resource<S, T> {
    let entry = &object.entry;
    Resource {
        kind,
        metadata: Metadata {
            id: object.name.to_string(),
            name: object.name.clone(),
            project: None,
            project_id: None,
            labels: entry.labels.clone(),
            generation: entry.generation,
            resource_version: object.version(),
            managed_by: entry.managed_by.clone(),
            created_at: entry.created_at,
            owner: None,
            partial: object.partial,
        },
        spec,
        status,
    }
}

macro_rules! declared {
    ($($resource:ident: $variant:ident($spec:ident) as $kind:ident, |$object:ident, $read:ident| $status:expr;)*) => {
        $(impl Declared for $resource {
            type Body = declared!(@body $variant $spec);

            const KIND: PolicyKind = PolicyKind::$variant;

            fn read(body: Self::Body) -> (Labels, PolicySpec, Option<Signed<KeyBinding>>) {
                declared!(@read $variant body)
            }

            fn show($object: NamedPolicy) -> Option<Self> {
                let PolicySpec::$variant($read) = $object.entry.spec.clone() else {
                    return None;
                };
                let status = $status;
                Some(resource(Kind::$kind, &$object, $read, status))
            }
        })*
    };
    (@body Token $spec:ident) => { PutKey<$spec> };
    (@body Device $spec:ident) => { PutKey<$spec> };
    (@body $variant:ident $spec:ident) => { PutRequest<$spec> };
    (@read Token $body:ident) => {
        ($body.labels, PolicySpec::Token($body.spec), $body.binding)
    };
    (@read Device $body:ident) => {
        ($body.labels, PolicySpec::Device($body.spec), $body.binding)
    };
    (@read $variant:ident $body:ident) => {
        ($body.labels, PolicySpec::$variant($body.spec), None)
    };
}

declared! {
    Project: Project(ProjectSpec) as Project, |object, spec| NoStatus {};
    User: User(UserSpec) as User, |object, spec| NoStatus {};
    Group: Group(GroupSpec) as Group, |object, spec| NoStatus {};
    Role: Role(RoleSpec) as Role, |object, spec| RoleStatus {
        builtin: BuiltinRole::named(&object.name).is_some(),
    };
    AclEntry: Acl(AclSpec) as AclEntry, |object, spec| NoStatus {};
    Token: Token(TokenSpec) as Token, |object, spec| TokenStatus {
        id: spec.id(),
        revoked: object.entry.revoked,
    };
    Device: Device(DeviceSpec) as Device, |object, spec| DeviceStatus {
        id: spec.id(),
        revoked: object.entry.revoked,
    };
    FleetSettingsObject: Settings(FleetSettings) as FleetSettings, |object, spec| NoStatus {};
}

/// Like the subject of an ACL entry, in one word.
fn author(creator: &Creator) -> String {
    match creator {
        Creator::User(user) => format!("user:{user}"),
        Creator::Token(token) => format!("token:{token}"),
        Creator::Service { name, node } => format!("service:{name}@{node}"),
        Creator::LocalAdmin { node, uid } => format!("uid:{uid}@{node}"),
    }
}

impl Declared for Grant {
    type Body = PutRequest<GrantSpec>;

    const KIND: PolicyKind = PolicyKind::Grant;

    fn read(body: Self::Body) -> (Labels, PolicySpec, Option<Signed<KeyBinding>>) {
        // The service finds out what the names mean and who asks. Until then nobody does, so a grant
        // that skipped the service would give nothing.
        let nobody = Creator::LocalAdmin {
            node: NodeId::new([0; 16]),
            uid: u32::MAX,
        };
        let spec = PolicySpec::Grant {
            spec: Box::new(body.spec),
            resolved: GrantResolved {
                creator: nobody,
                bound: BTreeMap::new(),
                images: BTreeMap::new(),
            },
        };
        (body.labels, spec, None)
    }

    fn show(object: NamedPolicy) -> Option<Self> {
        let PolicySpec::Grant { spec, resolved } = object.entry.spec.clone() else {
            return None;
        };
        let bound = resolved.bound.iter().map(|(vm, node)| BoundVm {
            vm: *vm,
            node: *node,
            name: None,
        });
        let status = GrantStatus {
            creator: author(&resolved.creator),
            bound: bound.collect(),
            images: resolved.images,
            usage: None,
        };
        let project = Some(spec.project.clone());
        let mut grant = resource(Kind::Grant, &object, *spec, status);
        grant.metadata.project = project;
        Some(grant)
    }
}

macro_rules! add {
    ($routes:ident: $($resource:ident $list:ident $get:ident $put:ident $delete:ident;)*) => {
        $(
            $routes.add(&ops::$list, list::<$resource>);
            $routes.add(&ops::$get, get::<$resource>);
            $routes.add(&ops::$put, put::<$resource>);
            $routes.add(&ops::$delete, delete::<$resource>);
        )*
    };
}

pub fn add(routes: &mut Routes) {
    add! { routes:
        Project PROJECT_LIST PROJECT_GET PROJECT_PUT PROJECT_DELETE;
        User USER_LIST USER_GET USER_PUT USER_DELETE;
        Group GROUP_LIST GROUP_GET GROUP_PUT GROUP_DELETE;
        Role ROLE_LIST ROLE_GET ROLE_PUT ROLE_DELETE;
        AclEntry ACL_LIST ACL_GET ACL_PUT ACL_DELETE;
        Token TOKEN_LIST TOKEN_GET TOKEN_PUT TOKEN_DELETE;
        Device DEVICE_LIST DEVICE_GET DEVICE_PUT DEVICE_DELETE;
    }
    routes.add(&ops::FLEET_SETTINGS_GET, fleet_settings);
    routes.add(&ops::FLEET_SETTINGS_PUT, put_fleet_settings);
    routes.add(&ops::GRANT_LIST, grants);
    routes.add(&ops::GRANT_GET, grant);
    routes.add(&ops::GRANT_PUT, put::<Grant>);
    routes.add(&ops::GRANT_DELETE, delete::<Grant>);
    routes.add(&ops::KEY_REVOKE, revoke);
    routes.add(&ops::ACCESS_EFFECTIVE, effective);
    routes.add(&ops::AUDIT_LIST, audit);
}

fn show<K: Declared>(object: NamedPolicy) -> Result<K, Problem> {
    K::show(object).ok_or_else(|| internal("the policy holds another kind of object than it says"))
}

/// The project comes from the object, so a grant is covered by the rights on its own project.
fn target_of(kind: PolicyKind, object: &NamedPolicy) -> Target {
    let name = object.name.clone();
    match (&object.entry.spec, kind) {
        (PolicySpec::Grant { spec, .. }, _) => Target::grant(name, spec.project.clone()),
        (PolicySpec::Project(_), _) => Target::project(name),
        (PolicySpec::Settings(_), _) => Target::fleet_settings(),
        (PolicySpec::Token(_) | PolicySpec::Device(_), kind) => {
            Target::key(ObjectRef::Policy { kind, name })
        }
        (_, kind) => Target::access(Some(ObjectRef::Policy { kind, name })),
    }
}

async fn visible<K: Declared>(call: &Call, query: &ListQuery) -> Result<List<K>, Problem> {
    call.audit_list().await?;
    let access = call.deps().late.access()?;
    let mut items = Vec::new();
    for object in access.list(call.principal()?, K::KIND).await? {
        let target = target_of(K::KIND, &object);
        let of_project = target.project.is_none() || K::KIND == PolicyKind::Project;
        let in_project = of_project || query.project.is_none() || target.project == query.project;
        if in_project && call.may(&target) {
            items.push(show(object)?);
        }
    }
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn list<K: Declared>(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<K>, Problem> {
    visible(&call, &query).await
}

async fn get<K: Declared>(call: Call, path: NamePath, _: NoQuery, _: NoBody) -> Result<K, Problem> {
    one(&call, &path.name).await
}

async fn one<K: Declared>(call: &Call, name: &Name) -> Result<K, Problem> {
    let target = call.policy(K::KIND, name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    show(call.deps().late.access()?.get(&permit).await?)
}

async fn put<K: Declared>(
    call: Call,
    path: NamePath,
    query: PutQuery,
    body: K::Body,
) -> Result<Applied<K>, Problem> {
    write(&call, path.name, &query, body).await
}

async fn fleet_settings(
    call: Call,
    _: NoPath,
    _: NoQuery,
    _: NoBody,
) -> Result<FleetSettingsObject, Problem> {
    one(&call, &Name::fleet_settings()).await
}

async fn put_fleet_settings(
    call: Call,
    _: NoPath,
    query: PutQuery,
    settings: PutRequest<FleetSettings>,
) -> Result<Applied<FleetSettingsObject>, Problem> {
    write(&call, Name::fleet_settings(), &query, settings).await
}

async fn write<K: Declared>(
    call: &Call,
    name: Name,
    query: &PutQuery,
    body: K::Body,
) -> Result<Applied<K>, Problem> {
    if !query.release {
        validated(&body)?;
    }
    let (labels, spec, binding) = K::read(body);
    let access = call.deps().late.access()?;
    let target = match (&spec, access.target(K::KIND, &name).await) {
        // A grant can move to another project, which takes rights in both of them.
        (PolicySpec::Grant { spec, .. }, existing) => {
            let mut target = Target::grant(name, spec.project.clone());
            match existing {
                Ok(existing) => {
                    call.screen(&existing).await?;
                    target.managed_by = existing.managed_by;
                }
                Err(problem) if problem.code == ProblemCode::NotFound => {}
                Err(problem) => return Err(problem),
            }
            target
        }
        (_, target) => target?,
    };
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.put_options(query)?;
    let applied = (access.put(&permit, labels, spec, binding, options)).await?;
    Ok(Applied {
        changed: applied.changed,
        object: show(applied.object)?,
    })
}

async fn delete<K: Declared>(
    call: Call,
    path: NamePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.policy(K::KIND, &path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    call.deps().late.access()?.delete(&permit, options).await?;
    Ok(NoBody)
}

impl Call {
    /// `None` if the caller may not see the VM or nobody says what it is called.
    async fn vm_name(&self, vm: VmId) -> Option<Name> {
        let fleet = self.deps().late.fleet().ok()?;
        let (vm, project) = (VmRef::Id(vm), Name::default_project());
        let record = fleet.locate(&vm, &project).await.ok()?;
        let record = self.record(&record).ok()?;
        self.has(Privilege::VmRead, &target_of_vm(&record))
            .then_some(record.name)
    }

    /// Adds what only other parts of the fleet know about the grants.
    async fn complete(&self, grants: &mut [Grant]) -> Result<(), Problem> {
        let until = Instant::now() + NAMES;
        let bound = grants.iter().flat_map(|grant| &grant.status.bound);
        let vms: BTreeSet<_> = bound.map(|bound| bound.vm).collect();
        let names = futures_util::stream::iter(vms).map(|vm| async move {
            let name = timeout_at(until, self.vm_name(vm)).await;
            Some((vm, name.ok()??))
        });
        let names = names.buffer_unordered(NAMES_AT_ONCE);
        let names: BTreeMap<_, _> = names.filter_map(std::future::ready).collect().await;
        for grant in grants {
            let workload = self.deps().late.workload()?;
            grant.status.usage = workload.usage(&grant.metadata.name).await?;
            for bound in &mut grant.status.bound {
                bound.name = names.get(&bound.vm).cloned();
            }
        }
        Ok(())
    }
}

async fn grants(
    call: Call,
    _: NoPath,
    query: ListQuery,
    _: NoBody,
) -> Result<List<Grant>, Problem> {
    let mut grants = visible(&call, &query).await?;
    call.complete(&mut grants.items).await?;
    Ok(grants)
}

async fn grant(call: Call, path: NamePath, _: NoQuery, _: NoBody) -> Result<Grant, Problem> {
    let mut grant = one(&call, &path.name).await?;
    call.complete(std::slice::from_mut(&mut grant)).await?;
    Ok(grant)
}

async fn revoke(
    call: Call,
    path: KeyPath,
    query: RevokeQuery,
    _: NoBody,
) -> Result<Applied<RevokedKey>, Problem> {
    let access = call.deps().late.access()?;
    let target = access.key_target(path.key).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    access.revoke_key(&permit, query.dry_run).await
}

async fn effective(
    call: Call,
    _: NoPath,
    query: EffectiveQuery,
    _: NoBody,
) -> Result<EffectiveAccess, Problem> {
    if query.user.is_some() && query.token.is_some() {
        return Err(invalid("ask about a user or about a token"));
    }
    let everybody = Target::access(None);
    call.permit(&everybody, Also::NOTHING).await?;
    let path = query.path.clone().unwrap_or(ScopePath::Root);
    let privileges = match query.subject() {
        None => call.privileges_at(&path)?,
        Some(subject) => {
            if !call.has(Privilege::AccessRead, &everybody) {
                let detail = "only somebody who may read the policy can ask about others";
                let denied = Denied::new(DenyCode::NoRole, detail);
                return Err(call.deny(&everybody, denied).await?);
            }
            let roster = call.roster()?;
            let known = effective_of(&call.context(&roster), &subject, &path);
            known.map_err(|denied| {
                let who = match &subject {
                    Subject::Token(name) => format!("the token {name}"),
                    Subject::User(name) => format!("the user {name}"),
                    other => format!("{other:?}"),
                };
                let detail = format!("{who} can do nothing: {denied}");
                Problem::new(ProblemCode::NotFound, detail)
            })?
        }
    };
    Ok(EffectiveAccess { path, privileges })
}

/// Every node sent as many records as one page has, so a page of them all is complete. It has more
/// when some share a time with its end, because the next page starts after that time.
fn page_of(mut records: Vec<AuditRecord>, size: usize, from_the_start: bool) -> Vec<AuditRecord> {
    records.sort_by_key(|record| record.at);
    let Some(spare) = records.len().checked_sub(size.max(1)) else {
        return records;
    };
    if from_the_start {
        let last = records[records.len() - spare - 1].at;
        records.truncate(records.partition_point(|record| record.at <= last));
    } else {
        let first = records[spare].at;
        records.drain(..records.partition_point(|record| record.at < first));
    }
    records
}

async fn audit(
    call: Call,
    _: NoPath,
    query: AuditQuery,
    _: NoBody,
) -> Result<List<AuditRecord>, Problem> {
    let target = Target::of_node(TargetKind::Audit, call.me());
    let permit = call.permit(&target, Also::NOTHING).await?;
    let size = query.page_size() as usize;
    let from_the_start = query.since.is_some();
    let local = query.local;
    let access = call.deps().late.access()?;
    let mut items = access.audit_list(&permit, query).await?;
    let is_from = |record: &AuditRecord, node| record.node == node;
    let unreachable = call.ask_others(local, &mut items, is_from).await?;
    Ok(List {
        items: page_of(items, size, from_the_start),
        unreachable,
    })
}
