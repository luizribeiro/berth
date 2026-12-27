//! What a guest asks about itself.

use roost_api::{NoBody, NoPath, NoQuery, Problem, ops};
use roost_auth::{Permit, Target};
use roost_types::{Name, VmRef};

use super::{
    call::{Also, Call},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    macro_rules! guest {
        ($op:ident, $method:ident) => {
            routes.add(
                &ops::$op,
                |call, _: NoPath, _: NoQuery, _: NoBody| async move {
                    let permit = call.permit_self().await?;
                    call.deps().late.workload()?.$method(&permit).await
                },
            );
        };
    }
    guest!(SELF_GET, self_info);
    guest!(SELF_METADATA, metadata);
    guest!(SELF_QUOTA, quota);
    guest!(SELF_DELETE, delete_self);
    routes.add(&ops::SELF_READY, |call, _, _, _| async move {
        let permit = call.permit_self().await?;
        call.deps().late.workload()?.ready(&permit).await?;
        Ok(NoBody)
    });
}

impl Call {
    async fn permit_self(&self) -> Result<Permit, Problem> {
        let who = self.guest()?;
        let who = who.ok_or_else(|| invalid("the caller is not a guest"))?;
        let vms = self.deps().late.vms()?;
        let vm = VmRef::Id(who.vm);
        let vm = vms.target(&vm, &Name::default_project()).await?;
        let target = Target::workload(who.vm, who.node, Some(who.incarnation), vm.temporary);
        self.permit(&target, Also::NOTHING).await
    }
}
