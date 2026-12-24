use async_trait::async_trait;
use berth_api::{
    AcceptInvite, Applied, ClaimFleet, CreateInvite, Fleet, Invite, JoinFleet, Node, NodeSettings,
    NodeSettingsObject, NodeSpec, Problem, PutRequest, Relay, RelaySpec, RosterHead, RosterPage,
};
use berth_auth::{NodeRef, Permit, Principal, Signed, Target};
use berth_fleet_core::{CallerEvidence, Change, Origin, Roster, RosterOp};
use berth_types::{InviteId, Name, NodeId, VmRef};
use std::sync::Arc;

use berth_service::{FanoutReply, FleetService, ForwardReply, ForwardRequest, WriteOptions};

use crate::FleetNode;

#[async_trait]
impl FleetService for FleetNode {
    fn roster(&self) -> Arc<Roster> {
        todo!()
    }

    async fn info(&self, _permit: &Permit) -> Result<Fleet, Problem> {
        Err(Problem::not_implemented("fleet.info"))
    }

    async fn roster_page(&self, _after: u64) -> Result<RosterPage, Problem> {
        Err(Problem::not_implemented("fleet.roster_page"))
    }

    async fn append(&self, _change: Signed<Change>) -> Result<RosterHead, Problem> {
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

    async fn claim(&self, _permit: &Permit, _claim: ClaimFleet) -> Result<Fleet, Problem> {
        Err(Problem::not_implemented("fleet.claim"))
    }

    async fn join(&self, _permit: &Permit, _join: JoinFleet) -> Result<Fleet, Problem> {
        Err(Problem::not_implemented("fleet.join"))
    }

    async fn invites(&self, _permit: &Permit) -> Result<Vec<Invite>, Problem> {
        Err(Problem::not_implemented("fleet.invites"))
    }

    async fn create_invite(
        &self,
        _permit: &Permit,
        _invite: CreateInvite,
    ) -> Result<Invite, Problem> {
        Err(Problem::not_implemented("fleet.create_invite"))
    }

    async fn revoke_invite(&self, _permit: &Permit, _invite: InviteId) -> Result<(), Problem> {
        Err(Problem::not_implemented("fleet.revoke_invite"))
    }

    async fn accept(&self, _accept: AcceptInvite) -> Result<RosterPage, Problem> {
        Err(Problem::not_implemented("fleet.accept"))
    }

    async fn node_target(&self, _node: &NodeRef) -> Result<Target, Problem> {
        Err(Problem::not_implemented("fleet.node_target"))
    }

    async fn nodes(&self, _principal: &Principal) -> Result<Vec<Node>, Problem> {
        Err(Problem::not_implemented("fleet.nodes"))
    }

    async fn node(&self, _permit: &Permit, _node: &NodeRef) -> Result<Node, Problem> {
        Err(Problem::not_implemented("fleet.node"))
    }

    async fn put_node(
        &self,
        _permit: &Permit,
        _node: &NodeRef,
        _put: PutRequest<NodeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Node>, Problem> {
        Err(Problem::not_implemented("fleet.put_node"))
    }

    async fn remove_node(
        &self,
        _permit: &Permit,
        _node: &NodeRef,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("fleet.remove_node"))
    }

    async fn settings(&self) -> Result<NodeSettingsObject, Problem> {
        Err(Problem::not_implemented("fleet.settings"))
    }

    async fn put_settings(
        &self,
        _permit: &Permit,
        _settings: PutRequest<NodeSettings>,
        _options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem> {
        Err(Problem::not_implemented("fleet.put_settings"))
    }

    async fn relay_target(&self, _relay: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("fleet.relay_target"))
    }

    async fn relays(&self, _principal: &Principal) -> Result<Vec<Relay>, Problem> {
        Err(Problem::not_implemented("fleet.relays"))
    }

    async fn relay(&self, _permit: &Permit, _name: &Name) -> Result<Relay, Problem> {
        Err(Problem::not_implemented("fleet.relay"))
    }

    async fn put_relay(
        &self,
        _permit: &Permit,
        _name: &Name,
        _relay: PutRequest<RelaySpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem> {
        Err(Problem::not_implemented("fleet.put_relay"))
    }

    async fn delete_relay(
        &self,
        _permit: &Permit,
        _name: &Name,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("fleet.delete_relay"))
    }

    async fn locate(&self, _vm: &VmRef, _project: &Name) -> Result<NodeId, Problem> {
        Err(Problem::not_implemented("fleet.locate"))
    }

    async fn forward(&self, _request: ForwardRequest) -> Result<ForwardReply, Problem> {
        Err(Problem::not_implemented("fleet.forward"))
    }

    async fn fanout(
        &self,
        _path_and_query: &str,
        _on_behalf: CallerEvidence,
    ) -> Result<Vec<FanoutReply>, Problem> {
        Err(Problem::not_implemented("fleet.fanout"))
    }
}
