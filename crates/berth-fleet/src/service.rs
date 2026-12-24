use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    AcceptInvite, AppendChange, Applied, AuthorityInfo, ClaimFleet, CreateInvite, Fleet, Invite,
    JoinFleet, Node, NodeSettings, NodeSettingsObject, NodeSpec, Problem, ProblemCode, PutRequest,
    Relay, RelaySpec, RosterHead, RosterPage, RosterQuery, RosterSync, VmCreated,
};
use berth_auth::{NodeRef, Nodes, Permit, Principal, Signed, Target};
use berth_fleet_core::{
    Origin, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, Roster, RosterOp, VmRecord,
};
use berth_service::{
    FanoutCaller, FanoutReply, FleetService, ForwardReply, ForwardRequest, ImageContent,
    WriteOptions,
};
use berth_types::{InviteId, Name, NodeId, Sha256, VmRef};
use tokio::sync::watch;

use crate::FleetNode;

#[async_trait]
impl FleetService for FleetNode {
    fn roster(&self) -> Arc<Roster> {
        self.roster.clone()
    }

    fn roster_changes(&self) -> watch::Receiver<Arc<Roster>> {
        self.changes.subscribe()
    }

    fn node_facts(&self) -> Arc<Nodes> {
        self.facts.clone()
    }

    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem> {
        permit.require("fleet.get")?;
        let (epoch, seq, head) = self.roster.head();
        let own_key = self.deps.node.signer.public();
        let authorities = self.roster.authorities();
        Ok(Fleet {
            id: self.roster.fleet_id(),
            node: self.deps.node.id,
            home: self.roster.home(),
            claimed: authorities.keys().any(|key| *key != own_key),
            authorities: (authorities.iter())
                .map(|(key, authority)| AuthorityInfo {
                    name: authority.name.clone(),
                    key: *key,
                    assurance: authority.assurance,
                })
                .collect(),
            epoch,
            seq,
            head,
        })
    }

    async fn roster_page(
        &self,
        permit: &Permit,
        query: RosterQuery,
    ) -> Result<RosterPage, Problem> {
        permit.require("roster.get")?;
        let (epoch, seq, head) = self.roster.head();
        // Counting from a fork needs both chains; from the start it is always right.
        let after = if query.epoch.is_none_or(|asked| asked == epoch) {
            query.after
        } else {
            0
        };
        Ok(RosterPage {
            genesis: self.chain.genesis().clone(),
            changes: self.chain.after(after).to_vec(),
            tombstones: self.chain.tombstones().cloned().collect(),
            epoch,
            seq,
            head,
        })
    }

    async fn append(&self, _change: AppendChange) -> Result<RosterHead, Problem> {
        Err(Problem::not_implemented("fleet.append"))
    }

    async fn submit(
        &self,
        _permit: &Permit,
        _op: RosterOp,
        _origin: Origin,
    ) -> Result<RosterHead, Problem> {
        Err(Problem::not_implemented("fleet.submit"))
    }

    async fn claim(&self, permit: &Permit, _claim: ClaimFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.claim")?;
        Err(Problem::not_implemented("fleet.claim"))
    }

    async fn join(&self, permit: &Permit, _join: JoinFleet) -> Result<Fleet, Problem> {
        permit.require("fleet.join")?;
        Err(Problem::not_implemented("fleet.join"))
    }

    async fn invite_target(&self, _invite: InviteId) -> Result<Target, Problem> {
        Err(Problem::not_implemented("fleet.invite_target"))
    }

    async fn invites(&self, _principal: &Principal) -> Result<Vec<Invite>, Problem> {
        Err(Problem::not_implemented("fleet.invites"))
    }

    async fn create_invite(
        &self,
        permit: &Permit,
        _invite: CreateInvite,
    ) -> Result<Invite, Problem> {
        permit.require("invite.create")?;
        Err(Problem::not_implemented("fleet.create_invite"))
    }

    async fn revoke_invite(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("invite.delete")?;
        Err(Problem::not_implemented("fleet.revoke_invite"))
    }

    async fn accept(&self, _accept: AcceptInvite) -> Result<RosterPage, Problem> {
        Err(Problem::not_implemented("fleet.accept"))
    }

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem> {
        let known = self.facts.values().find(|known| match node {
            NodeRef::Id(id) => known.id == *id,
            NodeRef::Name(name) => known.name == *name,
        });
        let known = known.ok_or_else(|| {
            Problem::new(ProblemCode::NotFound, format!("there is no node {node}"))
        })?;
        Ok(Target::node(known.id, &self.facts))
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
        _sync: RosterSync,
    ) -> Result<RosterPage, Problem> {
        permit.require("noderpc.roster")?;
        Err(Problem::not_implemented("fleet.answer_roster"))
    }
}
