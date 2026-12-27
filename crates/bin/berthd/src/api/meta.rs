use berth_api::{NoBody, NoPath, NoQuery, Problem, Version, WhoAmI, openapi, ops};
use berth_auth::{Target, TargetKind};
use serde_json::Value;

use super::{
    call::{Also, Call},
    routes::Routes,
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::VERSION_GET, version);
    routes.add(&ops::OPENAPI_GET, document);
    routes.add(&ops::WHOAMI_GET, whoami);
}

async fn version(_: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Version, Problem> {
    Ok(Version {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api: "v1".to_owned(),
    })
}

async fn document(_: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Value, Problem> {
    Ok(openapi().clone())
}

async fn whoami(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<WhoAmI, Problem> {
    let target = Target::of_node(TargetKind::System, call.me());
    call.permit(&target, Also::NOTHING).await?;
    Ok(WhoAmI {
        principal: call.principal()?.clone(),
        node: call.me(),
    })
}
