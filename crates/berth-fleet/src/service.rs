use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    AcceptInvite, AppendChange, Applied, ClaimFleet, CreateInvite, Fleet, Invite, JoinFleet, Node,
    NodeSettings, NodeSettingsObject, NodeSpec, Problem, ProblemCode, PutRequest, Relay, RelaySpec,
    RosterHead, RosterPage, RosterQuery, RosterSync, VmCreated,
};
use berth_auth::{NodeRef, Nodes, Permit, Principal, Signed, Target};
use berth_fleet_core::{
    Origin, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, Roster, RosterOp, VmRecord,
};
use berth_service::{
    About as _, FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest,
    ImageContent, WriteOptions,
};
use berth_types::{InviteId, Name, NodeId, Sha256, VmRef};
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
        permit.require("fleet.get")?;
        Ok(self.describe())
    }

    async fn roster_page(
        &self,
        permit: &Permit,
        query: RosterQuery,
    ) -> Result<RosterPage, Problem> {
        permit.require("roster.get")?;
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
        let changed = self.at_home(move |node, _, draft| {
            node.sign_change(&mut draft.chain, op, origin)?;
            Ok(head(&draft.chain))
        });
        changed.await
    }

    async fn claim(&self, permit: &Permit, claim: ClaimFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.claim")?;
        let origin = origin(self.deps.node.id, permit, None)?;
        self.claim_for(vec![claim.into()], origin).await?;
        Ok(self.describe())
    }

    async fn join(&self, permit: &Permit, join: JoinFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.join")?;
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
        permit.require("invite.create")?;
        self.announce(invite.invite, permit.target()).await
    }

    async fn revoke_invite(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("invite.delete")?;
        let origin = origin(self.deps.node.id, permit, None)?;
        self.revoke(permit.invite_id()?, origin).await
    }

    async fn accept(&self, accept: AcceptInvite) -> Result<RosterPage, Problem> {
        self.admit(accept).await
    }

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem> {
        let facts = self.node_facts();
        let known = facts.values().find(|known| match node {
            NodeRef::Id(id) => known.id == *id,
            NodeRef::Name(name) => known.name == *name,
        });
        let known = known.ok_or_else(|| {
            Problem::new(ProblemCode::NotFound, format!("there is no node {node}"))
        })?;
        Ok(Target::node(known.id, &facts))
    }

    async fn nodes(&self, _principal: &Principal, _local: bool) -> Result<Vec<Node>, Problem> {
        Err(Problem::not_implemented("fleet.nodes"))
    }

    async fn node(&self, permit: &Permit) -> Result<Node, Problem> {
        permit.require("node.get")?;
        Err(Problem::not_implemented("fleet.node"))
    }

    async fn put_node(
        &self,
        permit: &Permit,
        _put: PutRequest<NodeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Node>, Problem> {
        permit.require("node.put")?;
        Err(Problem::not_implemented("fleet.put_node"))
    }

    async fn remove_node(&self, permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        permit.require("node.delete")?;
        Err(Problem::not_implemented("fleet.remove_node"))
    }

    fn own_settings(&self) -> Arc<NodeSettings> {
        Arc::default()
    }

    async fn settings(&self, permit: &Permit) -> Result<NodeSettingsObject, Problem> {
        permit.require("node.settings.get")?;
        Err(Problem::not_implemented("fleet.settings"))
    }

    async fn put_settings(
        &self,
        permit: &Permit,
        _settings: PutRequest<NodeSettings>,
        _options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem> {
        permit.require("node.settings.put")?;
        Err(Problem::not_implemented("fleet.put_settings"))
    }

    async fn relay_target(&self, relay: &Name) -> Result<Target, Problem> {
        Ok(Target::relay(relay.clone()))
    }

    async fn relays(&self, _principal: &Principal) -> Result<Vec<Relay>, Problem> {
        Err(Problem::not_implemented("fleet.relays"))
    }

    async fn relay(&self, permit: &Permit) -> Result<Relay, Problem> {
        permit.require("relay.get")?;
        Err(Problem::not_implemented("fleet.relay"))
    }

    async fn put_relay(
        &self,
        permit: &Permit,
        _relay: PutRequest<RelaySpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem> {
        permit.require("relay.put")?;
        Err(Problem::not_implemented("fleet.put_relay"))
    }

    async fn delete_relay(&self, permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        permit.require("relay.delete")?;
        Err(Problem::not_implemented("fleet.delete_relay"))
    }

    async fn locate(&self, _vm: &VmRef, _project: &Name) -> Result<Signed<VmRecord>, Problem> {
        Err(Problem::not_implemented("fleet.locate"))
    }

    async fn forward(&self, _request: ForwardRequest) -> Result<ForwardReply, Problem> {
        Err(Problem::not_implemented("fleet.forward"))
    }

    async fn fanout(
        &self,
        _path_and_query: &str,
        _caller: FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem> {
        Err(Problem::not_implemented("fleet.fanout"))
    }

    async fn open_image(
        &self,
        _node: NodeId,
        _digest: &Sha256,
        _name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        Err(Problem::not_implemented("fleet.open_image"))
    }

    async fn answer_quote(
        &self,
        permit: &Permit,
        _request: QuoteRequest,
    ) -> Result<QuoteReply, Problem> {
        permit.require("noderpc.quote")?;
        Err(Problem::not_implemented("fleet.answer_quote"))
    }

    async fn answer_reserve(
        &self,
        permit: &Permit,
        _request: ReserveRequest,
    ) -> Result<ReserveReply, Problem> {
        permit.require("noderpc.reserve")?;
        Err(Problem::not_implemented("fleet.answer_reserve"))
    }

    async fn answer_created(
        &self,
        permit: &Permit,
        _request: ReserveRequest,
    ) -> Result<VmCreated, Problem> {
        permit.require("noderpc.created")?;
        Err(Problem::not_implemented("fleet.answer_created"))
    }

    async fn answer_roster(
        &self,
        permit: &Permit,
        sync: RosterSync,
    ) -> Result<RosterPage, Problem> {
        permit.require("noderpc.roster")?;
        self.answer_sync(permit, sync).await
    }
}
