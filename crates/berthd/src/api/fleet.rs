use berth_api::{
    AcceptInvite, AppendChange, Applied, ClaimFleet, CreateInvite, DeleteQuery, Fleet, Invite,
    InvitePath, JoinFleet, List, ListQuery, NamePath, NoBody, NoPath, NoQuery, Problem, PutQuery,
    PutRequest, Relay, RelaySpec, RosterHead, RosterPage, RosterQuery, Verdict, ops,
};
use berth_auth::{AllowReason, NodeRef, ObjectRef, Target};
use berth_fleet_core::InviteKind;
use berth_transport::PeerIdentity;

use super::{
    call::{Also, Call, describe, validated},
    routes::{Routes, invalid},
};

pub fn add(routes: &mut Routes) {
    routes.add(&ops::FLEET_GET, get);
    routes.add(&ops::ROSTER_GET, roster);
    routes.add(&ops::ROSTER_APPEND, append);
    routes.add(&ops::FLEET_CLAIM, claim);
    routes.add(&ops::FLEET_JOIN, join);
    routes.add(&ops::INVITE_LIST, invites);
    routes.add(&ops::INVITE_CREATE, create_invite);
    routes.add(&ops::INVITE_DELETE, delete_invite);
    routes.add(&ops::INVITE_ACCEPT, accept);
    routes.add(&ops::RELAY_LIST, relays);
    routes.add(&ops::RELAY_GET, relay);
    routes.add(&ops::RELAY_PUT, put_relay);
    routes.add(&ops::RELAY_DELETE, delete_relay);
}

async fn get(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<Fleet, Problem> {
    let permit = call.permit(&Target::fleet(), Also::NOTHING).await?;
    call.deps().late.fleet()?.info(&permit).await
}

async fn roster(
    call: Call,
    _: NoPath,
    query: RosterQuery,
    _: NoBody,
) -> Result<RosterPage, Problem> {
    let permit = call.permit(&Target::fleet(), Also::NOTHING).await?;
    call.deps().late.fleet()?.roster_page(&permit, query).await
}

impl Call {
    /// For the two operations that nobody asks who calls. What they bring is signed, and the fleet
    /// believes nothing else.
    async fn audit_signed<T>(
        &self,
        what: String,
        reason: AllowReason,
        result: impl Future<Output = Result<T, Problem>>,
    ) -> Result<T, Problem> {
        self.audit(what.clone(), Verdict::Allow { reason }).await?;
        let result = result.await;
        if let Err(problem) = &result {
            let reason = problem.detail.clone();
            self.audit(what, Verdict::Refused { reason }).await?;
        }
        result
    }
}

async fn append(
    call: Call,
    _: NoPath,
    _: NoQuery,
    change: AppendChange,
) -> Result<RosterHead, Problem> {
    let fleet = call.deps().late.fleet()?;
    let what = describe(&Target::fleet());
    let from = call.parts.extensions.get::<PeerIdentity>();
    let from = from.and_then(PeerIdentity::node);
    (call.audit_signed(what, AllowReason::Authority, fleet.append(change, from))).await
}

async fn accept(
    call: Call,
    _: NoPath,
    _: NoQuery,
    accept: AcceptInvite,
) -> Result<RosterPage, Problem> {
    let fleet = call.deps().late.fleet()?;
    let invite = accept.invite.peek_unverified()?;
    let what = format!("{} {}", describe(&Target::fleet()), invite.id);
    (call.audit_signed(what, AllowReason::Invite, fleet.accept(accept))).await
}

async fn claim(call: Call, _: NoPath, _: NoQuery, claim: ClaimFleet) -> Result<Fleet, Problem> {
    let permit = call.permit(&Target::fleet(), Also::NOTHING).await?;
    call.deps().late.fleet()?.claim(&permit, claim).await
}

async fn join(call: Call, _: NoPath, _: NoQuery, join: JoinFleet) -> Result<Fleet, Problem> {
    let fleet = call.deps().late.fleet()?;
    // Not the fleet, where the administrator of a node that was removed has no rights.
    let target = fleet.node_target(&NodeRef::Id(call.me())).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    fleet.join(&permit, join).await
}

async fn invites(call: Call, _: NoPath, _: NoQuery, _: NoBody) -> Result<List<Invite>, Problem> {
    call.audit_list().await?;
    let fleet = call.deps().late.fleet()?;
    let mut items = Vec::new();
    for invite in fleet.invites(call.principal()?).await? {
        let target = fleet.invite_target(invite.id).await?;
        if call.may(&target) {
            items.push(invite);
        }
    }
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn create_invite(
    call: Call,
    _: NoPath,
    _: NoQuery,
    invite: CreateInvite,
) -> Result<Invite, Problem> {
    // Which right it needs depends on what the invite says it is for. The fleet verifies the invite
    // and refuses one that is for something else than the permit.
    let grant = invite.invite.peek_unverified().map_err(invalid)?;
    let about = ObjectRef::Invite(grant.id);
    let device = Target::key(about.clone());
    let target = match grant.kind {
        InviteKind::Device { .. } if call.may(&device) => device,
        _ => Target {
            object: Some(about),
            ..Target::fleet()
        },
    };
    let permit = call.permit(&target, Also::NOTHING).await?;
    let fleet = call.deps().late.fleet()?;
    fleet.create_invite(&permit, invite).await
}

async fn delete_invite(
    call: Call,
    path: InvitePath,
    _: NoQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.invite(path.invite).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.fleet()?.revoke_invite(&permit).await?;
    Ok(NoBody)
}

async fn relays(call: Call, _: NoPath, _: ListQuery, _: NoBody) -> Result<List<Relay>, Problem> {
    call.audit_list().await?;
    let mut items = call.deps().late.fleet()?.relays(call.principal()?).await?;
    items.retain(|relay| call.may(&Target::relay(relay.metadata.name.clone())));
    Ok(List {
        items,
        unreachable: Vec::new(),
    })
}

async fn relay(call: Call, path: NamePath, _: NoQuery, _: NoBody) -> Result<Relay, Problem> {
    let target = call.relay(&path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    call.deps().late.fleet()?.relay(&permit).await
}

async fn put_relay(
    call: Call,
    path: NamePath,
    query: PutQuery,
    relay: PutRequest<RelaySpec>,
) -> Result<Applied<Relay>, Problem> {
    validated(&relay)?;
    let target = call.relay(&path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.put_options(&query)?;
    let fleet = call.deps().late.fleet()?;
    fleet.put_relay(&permit, relay, options).await
}

async fn delete_relay(
    call: Call,
    path: NamePath,
    query: DeleteQuery,
    _: NoBody,
) -> Result<NoBody, Problem> {
    let target = call.relay(&path.name).await?;
    let permit = call.permit(&target, Also::NOTHING).await?;
    let options = call.delete_options(query.dry_run, query.force)?;
    call.deps()
        .late
        .fleet()?
        .delete_relay(&permit, options)
        .await?;
    Ok(NoBody)
}
