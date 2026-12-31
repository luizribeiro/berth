use std::sync::Arc;

use async_trait::async_trait;
use roost_api::{
    AcceptInvite, AppendChange, Applied, AskProject, ClaimFleet, CreateInvite, CreateVm, Fleet,
    Invite, JoinFleet, Node, NodeSettings, NodeSettingsObject, NodeSpec, PlanReply, PlanRequest,
    Problem, ProjectContents, PutRequest, Relay, RelaySpec, RosterHead, RosterPage, RosterQuery,
    RosterSync, SystemAction, VmCreated, ops,
};
use roost_auth::{NodeRef, Nodes, Permit, Principal, Signed, Target};
use roost_fleet_core::{
    CallerEvidence, Origin, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, Roster,
    RosterOp, VmRecord,
};
use roost_service::{
    About as _, FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest,
    ImageContent, PlacementService, WriteOptions,
};
use roost_types::{InviteId, Manager, Name, NodeId, Sha256, VmId, VmRef};
use tokio::sync::watch;

use crate::{
    Handle,
    errors::internal,
    join::parse_token,
    membership::{everything, origin},
    sync::{head, page},
};

#[async_trait]
impl FleetService for Handle {
    fn roster(&self) -> Arc<Roster> {
        self.replica.roster()
    }

    fn roster_changes(&self) -> watch::Receiver<Arc<Roster>> {
        self.replica.rosters()
    }

    fn node_facts(&self) -> Arc<Nodes> {
        self.replica.now().facts.clone()
    }

    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem> {
        permit.require(ops::FLEET_GET.spec.id)?;
        Ok(self.describe())
    }

    async fn roster_page(
        &self,
        permit: &Permit,
        query: RosterQuery,
    ) -> Result<RosterPage, Problem> {
        permit.require(ops::ROSTER_GET.spec.id)?;
        let live = self.replica.now();
        let epoch = live.roster.head().0;
        // Counting from a fork needs both chains; from the start it is always right.
        if query.epoch.is_some_and(|asked| asked != epoch) {
            return Ok(everything(&live.chain));
        }
        Ok(page(&live.chain, live.chain.after(query.after).to_vec()))
    }

    async fn append(
        &self,
        change: AppendChange,
        from: Option<NodeId>,
    ) -> Result<RosterHead, Problem> {
        self.append_change(change, from).await
    }

    async fn submit(
        &self,
        permit: &Permit,
        op: RosterOp,
        origin: Origin,
    ) -> Result<RosterHead, Problem> {
        if permit.principal().is_none() {
            return Err(internal("nobody asks for this change"));
        }
        let changed = self.at_home(move |node, _, chain| {
            node.sign_change(chain, op, origin)?;
            Ok(head(chain))
        });
        changed.await
    }

    async fn claim(&self, permit: &Permit, claim: ClaimFleet) -> Result<Fleet, Problem> {
        permit.require(ops::FLEET_CLAIM.spec.id)?;
        let origin = origin(self.deps.node.id, permit, None)?;
        self.claim_for(vec![claim.into()], origin).await?;
        Ok(self.describe())
    }

    async fn join(&self, permit: &Permit, join: JoinFleet) -> Result<Fleet, Problem> {
        permit.require(ops::FLEET_JOIN.spec.id)?;
        self.join_fleet(parse_token(&join.invite)?, join.name)
            .await?;
        Ok(self.describe())
    }

    async fn invite_target(&self, invite: InviteId) -> Result<Target, Problem> {
        self.find_invite(invite).await
    }

    async fn invites(&self, _principal: &Principal) -> Result<Vec<Invite>, Problem> {
        self.list_invites().await
    }

    async fn create_invite(
        &self,
        permit: &Permit,
        invite: CreateInvite,
    ) -> Result<Invite, Problem> {
        permit.require(ops::INVITE_CREATE.spec.id)?;
        self.announce(invite.invite, permit.target()).await
    }

    async fn revoke_invite(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require(ops::INVITE_DELETE.spec.id)?;
        let origin = origin(self.deps.node.id, permit, None)?;
        self.revoke(permit.invite_id()?, origin).await
    }

    async fn accept(&self, accept: AcceptInvite) -> Result<RosterPage, Problem> {
        self.admit(accept).await
    }

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem> {
        let id = self.find_node(node)?;
        Ok(Target::node(id, &self.node_facts()))
    }

    async fn nodes(&self, _principal: &Principal, local: bool) -> Result<Vec<Node>, Problem> {
        self.list_nodes(local).await
    }

    async fn node(&self, permit: &Permit) -> Result<Node, Problem> {
        permit.require(ops::NODE_GET.spec.id)?;
        self.show_node(permit.node_id()?).await
    }

    async fn put_node(
        &self,
        permit: &Permit,
        put: PutRequest<NodeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Node>, Problem> {
        permit.require(ops::NODE_PUT.spec.id)?;
        let options = options.permitted_by(permit);
        self.write_node(permit, put, options).await
    }

    async fn remove_node(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require(ops::NODE_DELETE.spec.id)?;
        let options = options.permitted_by(permit);
        self.drop_node(permit, options).await
    }

    fn own_settings(&self) -> Arc<NodeSettings> {
        self.replica.settings()
    }

    async fn settings_manager(&self) -> Result<Option<Manager>, Problem> {
        self.manager_of_settings().await
    }

    async fn settings(&self, permit: &Permit) -> Result<NodeSettingsObject, Problem> {
        permit.require(ops::NODE_SETTINGS_GET.spec.id)?;
        self.show_settings(permit).await
    }

    async fn put_settings(
        &self,
        permit: &Permit,
        settings: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem> {
        permit.require(ops::NODE_SETTINGS_PUT.spec.id)?;
        let options = options.permitted_by(permit);
        self.write_settings(permit, settings, options).await
    }

    async fn change_system(&self, permit: &Permit, action: SystemAction) -> Result<(), Problem> {
        permit.require(ops::NODE_SYSTEM.spec.id)?;
        self.begin_change(permit, action).await
    }

    async fn relay_target(&self, relay: &Name) -> Result<Target, Problem> {
        Ok(Target::relay(relay.clone()))
    }

    async fn relays(&self, _principal: &Principal) -> Result<Vec<Relay>, Problem> {
        self.list_relays().await
    }

    async fn relay(&self, permit: &Permit) -> Result<Relay, Problem> {
        permit.require(ops::RELAY_GET.spec.id)?;
        self.show_relay(permit.relay_name()?).await
    }

    async fn put_relay(
        &self,
        permit: &Permit,
        relay: PutRequest<RelaySpec>,
        options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem> {
        permit.require(ops::RELAY_PUT.spec.id)?;
        let options = options.permitted_by(permit);
        self.write_relay(permit, relay, options).await
    }

    async fn delete_relay(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        permit.require(ops::RELAY_DELETE.spec.id)?;
        let options = options.permitted_by(permit);
        self.drop_relay(permit, options).await
    }

    async fn locate(&self, vm: &VmRef, project: &Name) -> Result<Signed<VmRecord>, Problem> {
        self.find_vm(vm, project).await
    }

    async fn check_alone(
        &self,
        vm: &VmRef,
        project: &Name,
        caller: &Principal,
    ) -> Result<(), Problem> {
        self.check_own_name(vm, project, caller).await
    }

    async fn check_free(
        &self,
        name: &Name,
        project: &Name,
        vm: VmId,
        caller: &Principal,
    ) -> Result<(), Problem> {
        self.check_new_name(name, project, vm, caller).await
    }

    async fn move_stream(&self, node: NodeId) -> Result<roost_transport::BoxIo, Problem> {
        self.open_move(node).await
    }

    async fn forward(&self, request: ForwardRequest) -> Result<ForwardReply, Problem> {
        self.pass_on(request).await
    }

    async fn fanout(
        &self,
        path_and_query: &str,
        caller: FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem> {
        self.ask_all(path_and_query, &caller).await
    }

    async fn ask_project(
        &self,
        ask: AskProject,
    ) -> Result<Vec<FanoutReply<ProjectContents>>, Problem> {
        self.look_into(ask).await
    }

    async fn catch_up(&self) -> Result<(), Problem> {
        self.ask_home().await
    }

    async fn open_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        self.fetch_image(node, digest, name).await
    }

    async fn answer_quote(
        &self,
        permit: &Permit,
        request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        permit.require(ops::NODERPC_QUOTE.spec.id)?;
        self.quote_for(permit, request).await
    }

    async fn answer_reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require(ops::NODERPC_RESERVE.spec.id)?;
        self.reserve_for(permit, request).await
    }

    async fn answer_created(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<VmCreated, Problem> {
        permit.require(ops::NODERPC_CREATED.spec.id)?;
        self.created_for(permit, request).await
    }

    async fn answer_roster(
        &self,
        permit: &Permit,
        sync: RosterSync,
    ) -> Result<RosterPage, Problem> {
        permit.require(ops::NODERPC_ROSTER.spec.id)?;
        self.answer_sync(permit, sync).await
    }
}

#[async_trait]
impl PlacementService for Handle {
    async fn plan(
        &self,
        permit: &Permit,
        request: PlanRequest,
        manager: Option<Manager>,
    ) -> Result<PlanReply, Problem> {
        permit.require(ops::PLACEMENT_PLAN.spec.id)?;
        self.explain(permit, request, manager.as_ref()).await
    }

    async fn create(
        &self,
        permit: &Permit,
        request: CreateVm,
        body: Vec<u8>,
        evidence: CallerEvidence,
        manager: Option<Manager>,
    ) -> Result<VmCreated, Problem> {
        permit.require(ops::VM_CREATE.spec.id)?;
        self.create_vm(permit, request, body, evidence, manager)
            .await
    }

    async fn may_have_made(&self, vm: VmId, project: &Name) -> Result<bool, Problem> {
        self.has_made(vm, project).await
    }

    async fn managed(
        &self,
        manager: &Manager,
        project: &Name,
        name: &Name,
    ) -> Result<NodeId, Problem> {
        self.find_managed(manager, project, name).await
    }
}
