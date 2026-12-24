use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    AcceptInvite, Applied, ClaimFleet, CreateInvite, Fleet, Invite, JoinFleet, Node, NodeSettings,
    NodeSettingsObject, NodeSpec, Problem, PutRequest, Relay, RelaySpec, RosterHead, RosterPage,
};
use berth_auth::{NodeRef, Permit, Principal, Signed, Target};
use berth_fleet_core::{CallerEvidence, Change, Origin, Roster, RosterOp};
use berth_transport::BoxIo;
use berth_types::{InviteId, Name, NodeId, VmRef};
use bytes::Bytes;

use crate::WriteOptions;

/// A request sent to another node for a caller that has no key: a guest or a local user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardRequest {
    pub node: NodeId,
    pub method: String,
    pub path_and_query: String,
    /// Only headers that the proof covers.
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub on_behalf: CallerEvidence,
}

pub enum ForwardReply {
    Response {
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    },
    Upgraded(BoxIo),
}

pub struct FanoutReply {
    pub node: NodeId,
    pub name: Name,
    pub reply: Result<serde_json::Value, Problem>,
}

/// Membership, the roster, and everything that involves another node.
#[async_trait]
pub trait FleetService: Send + Sync {
    fn roster(&self) -> Arc<Roster>;
    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem>;
    async fn roster_page(&self, after: u64) -> Result<RosterPage, Problem>;
    /// Checks that an authority signed the change, and that it follows the current head.
    async fn append(&self, change: Signed<Change>) -> Result<RosterHead, Problem>;
    /// Signs an operation with the home node's key. Refused on any other node.
    async fn submit(
        &self,
        permit: &Permit,
        op: RosterOp,
        origin: Origin,
    ) -> Result<RosterHead, Problem>;

    async fn claim(&self, permit: &Permit, claim: ClaimFleet) -> Result<Fleet, Problem>;
    async fn join(&self, permit: &Permit, join: JoinFleet) -> Result<Fleet, Problem>;
    async fn invites(&self, permit: &Permit) -> Result<Vec<Invite>, Problem>;
    async fn create_invite(&self, permit: &Permit, invite: CreateInvite)
    -> Result<Invite, Problem>;
    async fn revoke_invite(&self, permit: &Permit, invite: InviteId) -> Result<(), Problem>;
    /// Needs no permit: the invite and the one-time key are the proof.
    async fn accept(&self, accept: AcceptInvite) -> Result<RosterPage, Problem>;

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem>;
    async fn nodes(&self, principal: &Principal) -> Result<Vec<Node>, Problem>;
    async fn node(&self, permit: &Permit, node: &NodeRef) -> Result<Node, Problem>;
    async fn put_node(
        &self,
        permit: &Permit,
        node: &NodeRef,
        put: PutRequest<NodeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Node>, Problem>;
    async fn remove_node(
        &self,
        permit: &Permit,
        node: &NodeRef,
        options: WriteOptions,
    ) -> Result<(), Problem>;
    /// Settings of this node.
    async fn settings(&self) -> Result<NodeSettingsObject, Problem>;
    async fn put_settings(
        &self,
        permit: &Permit,
        settings: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem>;

    async fn relay_target(&self, relay: &Name) -> Result<Target, Problem>;
    async fn relays(&self, principal: &Principal) -> Result<Vec<Relay>, Problem>;
    async fn relay(&self, permit: &Permit, name: &Name) -> Result<Relay, Problem>;
    async fn put_relay(
        &self,
        permit: &Permit,
        name: &Name,
        relay: PutRequest<RelaySpec>,
        options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem>;
    async fn delete_relay(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem>;

    async fn locate(&self, vm: &VmRef, project: &Name) -> Result<NodeId, Problem>;
    async fn forward(&self, request: ForwardRequest) -> Result<ForwardReply, Problem>;
    /// Sends one read to every other node. A node that does not answer is reported, not skipped.
    async fn fanout(
        &self,
        path_and_query: &str,
        on_behalf: CallerEvidence,
    ) -> Result<Vec<FanoutReply>, Problem>;
}
