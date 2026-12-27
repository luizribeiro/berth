use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use roost_api::{
    AcceptInvite, AppendChange, Applied, AskProject, ClaimFleet, CreateInvite, Fleet, Invite,
    JoinFleet, Method, Node, NodeSettings, NodeSettingsObject, NodeSpec, Problem, ProblemCode,
    ProjectContents, PutRequest, Relay, RelaySpec, RosterHead, RosterPage, RosterQuery, RosterSync,
    SystemAction, VmCreated,
};
use roost_auth::{
    ChannelPrincipal, KeyDirectory, NodeRef, Nodes, Permit, Principal, RequestProof, Signed,
    SignerId, Target, Verified,
};
use roost_fleet_core::{
    Origin, QuoteReply, QuoteRequest, ReserveReply, ReserveRequest, Roster, RosterOp, VmRecord,
};
use roost_transport::BoxIo;
use roost_types::{InviteId, Manager, Name, NodeId, Sha256, VmId, VmRef};
use tokio::sync::watch;

use crate::{ImageContent, WriteOptions};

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
    Proof {
        proof: Signed<RequestProof>,
        /// The headers of the request that the proof covers.
        headers: Vec<(String, String)>,
    },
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

pub struct FanoutReply<T = serde_json::Value> {
    pub node: NodeId,
    pub name: Name,
    pub reply: Result<T, Problem>,
}

/// Membership, the roster, and everything that involves another node.
#[async_trait]
pub trait FleetService: Send + Sync {
    fn roster(&self) -> Arc<Roster>;
    /// Whatever stays open has to be checked again when this changes.
    fn roster_changes(&self) -> watch::Receiver<Arc<Roster>>;
    /// What the roster says about every node, for [`roost_auth::Target`].
    fn node_facts(&self) -> Arc<Nodes>;
    async fn info(&self, permit: &Permit) -> Result<Fleet, Problem>;
    async fn roster_page(&self, permit: &Permit, query: RosterQuery)
    -> Result<RosterPage, Problem>;
    /// Needs no permit, because an authority signed it. A tombstone takes effect at any node, even if
    /// the home node is gone. `from` is the node that passed it on, if it does not come from whoever
    /// signed it.
    async fn append(
        &self,
        change: AppendChange,
        from: Option<NodeId>,
    ) -> Result<RosterHead, Problem>;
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
    /// This node, and unless `local` every other one of the roster as last heard of. What a node says
    /// about itself is better.
    async fn nodes(&self, principal: &Principal, local: bool) -> Result<Vec<Node>, Problem>;
    async fn node(&self, permit: &Permit) -> Result<Node, Problem>;
    async fn put_node(
        &self,
        permit: &Permit,
        put: PutRequest<NodeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Node>, Problem>;
    async fn remove_node(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;
    fn own_settings(&self) -> Arc<NodeSettings>;
    /// Who manages them, which may be somebody else than the manager of the node itself.
    async fn settings_manager(&self) -> Result<Option<Manager>, Problem>;
    /// Settings of this node.
    async fn settings(&self, permit: &Permit) -> Result<NodeSettingsObject, Problem>;
    async fn put_settings(
        &self,
        permit: &Permit,
        settings: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem>;

    /// Returns once the change has begun. `NodeStatus::os` says what becomes of it.
    async fn change_system(&self, _permit: &Permit, _action: SystemAction) -> Result<(), Problem> {
        Err(Problem::not_implemented("changing the system of a node"))
    }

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
    /// Fails with `ClaimedTwice` if this node has the VM, and another one that answers has one of
    /// the same name too. Names the other one only to a caller that may see it.
    async fn check_alone(
        &self,
        vm: &VmRef,
        project: &Name,
        caller: &Principal,
    ) -> Result<(), Problem>;
    /// Fails if a VM other than this one has the name, here or on a node that answers. Names that one
    /// only to a caller that may see it.
    async fn check_free(
        &self,
        name: &Name,
        project: &Name,
        vm: VmId,
        caller: &Principal,
    ) -> Result<(), Problem>;
    async fn move_stream(&self, _node: NodeId) -> Result<BoxIo, Problem> {
        Err(Problem::not_implemented("moving VMs between nodes"))
    }

    async fn forward(&self, request: ForwardRequest) -> Result<ForwardReply, Problem>;
    /// Sends one read to every other node. A node that does not answer is reported, not skipped.
    async fn fanout(
        &self,
        path_and_query: &str,
        caller: FanoutCaller,
    ) -> Result<Vec<FanoutReply>, Problem>;
    /// Asks every other node with `noderpc.project`, as this node itself. A node that does not answer
    /// is reported, not skipped.
    async fn ask_project(
        &self,
        _ask: AskProject,
    ) -> Result<Vec<FanoutReply<ProjectContents>>, Problem> {
        if self.roster().nodes().count() == 1 {
            return Ok(Vec::new());
        }
        let what = "asking other nodes what they have in a project";
        Err(Problem::not_implemented(what))
    }
    /// Fetches what the home node has added to the roster until now. Fails unless the roster of this
    /// node has all of it afterwards, also if this node cannot read some of it. Takes well below
    /// [`roost_fleet_core::REPLY_DEADLINE`], which is for the reserve that waits for it.
    async fn catch_up(&self) -> Result<(), Problem> {
        if self.roster().nodes().count() == 1 {
            return Ok(());
        }
        Err(Problem::not_implemented("asking the home node for news"))
    }
    /// An image of another node, which sends it only if it knows the content by the same name.
    /// Whoever reads the bytes has to check the digest.
    async fn open_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem>;

    /// The answers to other nodes. The permit names the node that asks. Before anything is held for
    /// it, the caller that it acts for is verified and authorized here.
    async fn answer_quote(
        &self,
        permit: &Permit,
        request: QuoteRequest,
    ) -> Result<QuoteReply, Problem>;
    async fn answer_reserve(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<ReserveReply, Problem>;
    /// The VM that the request made, or one that an earlier create of the same name made.
    async fn answer_created(
        &self,
        permit: &Permit,
        request: ReserveRequest,
    ) -> Result<VmCreated, Problem>;
    async fn answer_roster(&self, permit: &Permit, sync: RosterSync)
    -> Result<RosterPage, Problem>;
}

/// Reads the record of a VM. Only the node that runs a VM can say so.
pub fn own_record(keys: &dyn KeyDirectory, signed: &Signed<VmRecord>) -> Result<VmRecord, Problem> {
    let key = signed.claimed_key();
    let record = signed.verify(key).map(Verified::into_inner);
    let record = record.ok().filter(|record| {
        let known = keys.key(&SignerId::Node(record.node));
        record.fleet == keys.fleet()
            && record.is_consistent()
            && known.is_some_and(|known| known.key == *key && !known.revoked)
    });
    record.ok_or_else(|| {
        let detail = "a node claims a VM with a record that is not its own";
        Problem::new(ProblemCode::Internal, detail)
    })
}
