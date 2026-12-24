use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{
    AcceptInvite, AppendChange, Applied, ClaimFleet, CreateInvite, Fleet, Invite, JoinFleet,
    Method, Node, NodeSettings, NodeSettingsObject, NodeSpec, Problem, PutRequest, Relay,
    RelaySpec, RosterHead, RosterPage, RosterQuery,
};
use berth_auth::{
    ChannelPrincipal, NodeRef, Nodes, Permit, Principal, RequestProof, Signed, Target,
};
use berth_fleet_core::{Origin, Roster, RosterOp, VmRecord};
use berth_transport::BoxIo;
use berth_types::{InviteId, Name, NodeId, VmRef};
use bytes::Bytes;

use crate::WriteOptions;

/// A request sent to another node for a caller that has no key: a guest or a local user. This node
/// signs it, and the other node works out itself what the caller may do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardRequest {
    pub node: NodeId,
    pub method: Method,
    pub path_and_query: String,
    /// Only headers that the proof covers.
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub on_behalf: ChannelPrincipal,
}

/// Who asks every node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FanoutCaller {
    /// Signed for the whole fleet, so it is passed on as it is.
    Proof(Signed<RequestProof>),
    /// This node signs for it, like for a [`ForwardRequest`].
    Channel(ChannelPrincipal),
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
    /// What the roster says about every node, for [`berth_auth::Target`].
    fn node_facts(&self) -> Arc<Nodes>;
    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem>;
    async fn roster_page(&self, permit: &Permit, query: RosterQuery)
    -> Result<RosterPage, Problem>;
    /// Needs no permit, because an authority signed it. A tombstone takes effect at any node, even if
    /// the home node is gone.
    async fn append(&self, change: AppendChange) -> Result<RosterHead, Problem>;
    /// Signs an operation with the home node's key. Refused on any other node.
    async fn submit(
        &self,
        permit: &Permit,
        op: RosterOp,
        origin: Origin,
    ) -> Result<RosterHead, Problem>;

    async fn claim(&self, permit: &Permit, claim: ClaimFleet) -> Result<Fleet, Problem>;
    async fn join(&self, permit: &Permit, join: JoinFleet) -> Result<Fleet, Problem>;
    /// A user's own device invites are about a key, and all others about the fleet.
    async fn invite_target(&self, invite: InviteId) -> Result<Target, Problem>;
    async fn invites(&self, principal: &Principal) -> Result<Vec<Invite>, Problem>;
    async fn create_invite(&self, permit: &Permit, invite: CreateInvite)
    -> Result<Invite, Problem>;
    async fn revoke_invite(&self, permit: &Permit) -> Result<(), Problem>;
    /// Needs no permit: the invite and the one-time key are the proof.
    async fn accept(&self, accept: AcceptInvite) -> Result<RosterPage, Problem>;

    async fn node_target(&self, node: &NodeRef) -> Result<Target, Problem>;
    async fn nodes(&self, principal: &Principal) -> Result<Vec<Node>, Problem>;
    async fn node(&self, permit: &Permit) -> Result<Node, Problem>;
    async fn put_node(
        &self,
        permit: &Permit,
        put: PutRequest<NodeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Node>, Problem>;
    async fn remove_node(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;
    /// Settings of this node.
    async fn settings(&self, permit: &Permit) -> Result<NodeSettingsObject, Problem>;
    async fn put_settings(
        &self,
        permit: &Permit,
        settings: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem>;

    async fn relay_target(&self, relay: &Name) -> Result<Target, Problem>;
    async fn relays(&self, principal: &Principal) -> Result<Vec<Relay>, Problem>;
    async fn relay(&self, permit: &Permit) -> Result<Relay, Problem>;
    async fn put_relay(
        &self,
        permit: &Permit,
        relay: PutRequest<RelaySpec>,
        options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem>;
    async fn delete_relay(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;

    /// Asks every node. `Unreachable` instead of `NotFound` when one of them did not answer, and
    /// `ClaimedTwice` when two of them hold it.
    async fn locate(&self, vm: &VmRef, project: &Name) -> Result<Signed<VmRecord>, Problem>;
    async fn forward(&self, request: ForwardRequest) -> Result<ForwardReply, Problem>;
    /// Sends one read to every other node. A node that does not answer is reported, not skipped.
    async fn fanout(
        &self,
        path_and_query: &str,
        caller: FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem>;
}
