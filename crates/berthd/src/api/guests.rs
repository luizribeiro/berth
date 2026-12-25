//! What a guest asks about itself.

use berth_api::{NoBody, NoPath, NoQuery, Operation, Problem, Quota, SelfInfo, SelfMetadata, ops};
use berth_auth::{Permit, Target, VmClassTag};
use berth_types::{Name, VmRef};

use super::{
    call::{Also, Call},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::SELF_GET, get);
    routes.add(&ops::SELF_METADATA, metadata);
    routes.add(&ops::SELF_QUOTA, quota);
    routes.add(&ops::SELF_READY, ready);
    routes.add(&ops::SELF_DELETE, delete);
}

impl Call {
    async fn permit_self(&self) -> Result<Permit, Problem> {
        let who = self.guest()?;
        let who = who.ok_or_else(|| invalid("the caller is not a guest"))?;
        let vms = self.deps().late.vms()?;
        let vm = VmRef::Id(who.vm);
        let vm = vms.target(&vm, &Name::default_project()).await?;
        // Some of what a guest may do to itself is only for sandboxes.
        let class = vm.class.unwrap_or(VmClassTag::Pet);
        let target = Target::workload(who.vm, who.node, Some(who.incarnation), class);
        self.permit(&target, Also::NOTHING).await
    }
}

async fn get(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<SelfInfo, Problem> {
    let permit = call.permit_self().await?;
    call.deps().late.workload()?.self_info(&permit).await
}

async fn metadata(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<SelfMetadata, Problem> {
    let permit = call.permit_self().await?;
    call.deps().late.workload()?.metadata(&permit).await
}

async fn quota(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Quota, Problem> {
    let permit = call.permit_self().await?;
    call.deps().late.workload()?.quota(&permit).await
}

async fn ready(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<NoBody, Problem> {
    let permit = call.permit_self().await?;
    call.deps().late.workload()?.ready(&permit).await?;
    Ok(NoBody)
}

async fn delete(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Operation, Problem> {
    let permit = call.permit_self().await?;
    call.deps().late.workload()?.delete_self(&permit).await
}
