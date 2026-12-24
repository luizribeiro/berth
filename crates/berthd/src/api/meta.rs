use berth_api::{
    AuditQuery, AuditRecord, EffectiveAccess, EffectiveQuery, Fleet, List, NoBody, NoPath, NoQuery,
    Problem, RosterPage, RosterQuery, Version, WhoAmI, openapi, ops,
};
use berth_auth::{ScopePath, Target, TargetKind};
use serde_json::Value;

use super::{call::Call, routes::Routes};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VERSION_GET, version);
    routes.add(&ops::OPENAPI_GET, document);
    routes.add(&ops::WHOAMI_GET, whoami);
    routes.add(&ops::ACCESS_EFFECTIVE, effective);
    routes.add(&ops::FLEET_GET, fleet);
    routes.add(&ops::ROSTER_GET, roster);
    routes.add(&ops::AUDIT_LIST, audit);
}

async fn version(_: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Version, Problem> {
    Ok(Version {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api: "v1".to_owned(),
    })
}

async fn document(_: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Value, Problem> {
    Ok(openapi())
}

async fn whoami(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<WhoAmI, Problem> {
    let target = Target::of_node(TargetKind::System, call.me());
    call.permit(target, None).await?;
    Ok(WhoAmI {
        principal: call.principal()?.clone(),
        node: call.me(),
    })
}

async fn effective(
    call: Call,
    _: NoPath,
    query: EffectiveQuery,
    _: NoBody,
) -> Result<EffectiveAccess, Problem> {
    call.permit(Target::access(None), None).await?;
    if query.subject().is_some() {
        return Err(Problem::not_implemented(
            "showing what somebody else may do",
        ));
    }
    let path = query.path.unwrap_or(ScopePath::Root);
    Ok(EffectiveAccess {
        privileges: call.privileges_at(&path)?,
        path,
    })
}

async fn fleet(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Fleet, Problem> {
    let permit = call.permit(Target::fleet(), None).await?;
    call.deps().late.fleet()?.info(&permit).await
}

async fn roster(
    call: Call,
    _: NoPath,
    query: RosterQuery,
    _: NoBody,
) -> Result<RosterPage, Problem> {
    let permit = call.permit(Target::fleet(), None).await?;
    call.deps().late.fleet()?.roster_page(&permit, query).await
}

async fn audit(
    call: Call,
    _: NoPath,
    query: AuditQuery,
    _: NoBody,
) -> Result<List<AuditRecord>, Problem> {
    let target = Target::of_node(TargetKind::Audit, call.me());
    let permit = call.permit(target, None).await?;
    call.check_alone(query.local)?;
    Ok(List {
        items: (call.deps().late.access()?.audit_list(&permit, query)).await?,
        unreachable: Vec::new(),
    })
}
