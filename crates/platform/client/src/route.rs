use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use roost_api::RosterPage;
use roost_auth::RequestTarget;
use roost_fleet_core::{ChainStore, NodeAddr, NodeRecord, Roster, RosterError};
use roost_transport::Connection;
use roost_types::{Epoch, FleetId, NodeId, VmId};

use crate::{ClientError, Context, RequestSigner, draft::Hosted};

/// Who gets the requests, and what makes them trust the caller.
pub(crate) enum Route {
    /// One node, which knows the caller by the channel or by what is in the body.
    Channel(NodeAddr),
    Fleet {
        signer: RequestSigner,
        context: Context,
    },
}

/// What this client has learned about the fleet since it started.
#[derive(Default)]
pub(crate) struct Learned {
    pub(crate) entry: Option<NodeAddr>,
    pub(crate) home: Option<NodeId>,
    // Routing hints can come from redirects. Only signed records establish a change of owner.
    pub(crate) owners: BTreeMap<VmId, (FleetId, NodeId, Epoch)>,
    pub(crate) hosts: BTreeMap<Hosted, NodeId>,
    pub(crate) roster: Option<Arc<Roster>>,
    /// The newest change that this device has seen. A survey also hears older rosters, and none of
    /// them becomes `roster`.
    pub(crate) seen: Option<(Epoch, u64)>,
    pub(crate) connections: BTreeMap<NodeId, Arc<dyn Connection>>,
}

/// Remembering a host only saves a detour, so there is no harm in forgetting all of them.
const MAX_HOSTS: usize = 4096;

impl Learned {
    pub(crate) fn remember(&mut self, hosted: Hosted, node: NodeId) {
        if self.hosts.len() >= MAX_HOSTS {
            self.hosts.clear();
        }
        self.hosts.insert(hosted, node);
    }

    pub(crate) fn remember_owner(&mut self, vm: VmId, fleet: FleetId, node: NodeId, epoch: Epoch) {
        if self.owners.len() >= MAX_HOSTS && !self.owners.contains_key(&vm) {
            self.owners.pop_first();
        }
        self.owners.insert(vm, (fleet, node, epoch));
    }

    /// The home node, and what this device has verified about `node`.
    pub(crate) fn about(
        &self,
        context: &Context,
        node: &NodeId,
    ) -> (Option<NodeId>, Option<NodeRecord>) {
        match &self.roster {
            Some(roster) => (Some(roster.home()), roster.node(node).cloned()),
            None => {
                let mut members = context.members.iter();
                let known = members.find(|member| member.id == *node);
                (context.home, known.cloned())
            }
        }
    }

    /// Whether a node may answer for the others without being chosen for that. It sees what goes
    /// through it, and says which node gets a VM and what the names of images mean. Nobody trusts a
    /// node with that which takes only VMs that name it. The home node is trusted with the roster.
    pub(crate) fn may_answer(&self, context: &Context, node: &NodeId) -> bool {
        let (home, record) = self.about(context, node);
        home == Some(*node) || record.is_none_or(|record| !record.explicit_only)
    }
}

/// Where a request goes, and the target its proof names. Without a target it is not signed.
pub(crate) struct Destination {
    pub(crate) node: NodeAddr,
    pub(crate) target: Option<RequestTarget>,
    /// Comes from an earlier answer, so it may be out of date.
    pub(crate) remembered: bool,
}

impl Destination {
    pub(crate) fn channel(node: NodeAddr) -> Self {
        Self {
            node,
            target: None,
            remembered: false,
        }
    }

    pub(crate) fn node(node: NodeAddr) -> Self {
        Self {
            target: Some(RequestTarget::Node(node.node)),
            node,
            remembered: false,
        }
    }
}

/// Adds the addresses that are missing.
pub(crate) fn extend(known: &mut Vec<SocketAddr>, more: &[SocketAddr]) {
    for address in more {
        if !known.contains(address) {
            known.push(*address);
        }
    }
}

/// How to reach a node of the fleet.
pub fn node_address(roster: &Roster, node: &NodeRecord) -> NodeAddr {
    NodeAddr {
        node: node.id,
        transport_key: node.transport_key,
        direct: node.addrs.clone(),
        relays: roster
            .relays()
            .filter(|relay| !relay.disabled)
            .cloned()
            .collect(),
    }
}

/// Follows every signed change and removal from the genesis, so the node that sent the page need not be
/// trusted. With `None` it accepts any fleet, which only makes sense on a local socket.
pub fn verify_roster(fleet: Option<FleetId>, page: RosterPage) -> Result<ChainStore, ClientError> {
    verify_since(fleet, page, None)
}

/// Like [`verify_roster`], and refuses a roster that ends before what this device has `seen`.
pub(crate) fn verify_since(
    fleet: Option<FleetId>,
    page: RosterPage,
    seen: Option<(Epoch, u64)>,
) -> Result<ChainStore, ClientError> {
    let invalid =
        |error: &dyn std::fmt::Display| ClientError::Reply(format!("the roster: {error}"));
    let chain = ChainStore::load(page.genesis, page.changes, page.tombstones, seen);
    let chain = chain.map_err(|error| match (error, seen) {
        (RosterError::RolledBack, Some(seen)) => rolled_back(seen),
        (error, _) => invalid(&error),
    })?;
    let sent = chain.roster().fleet_id();
    if let Some(fleet) = fleet.filter(|fleet| sent != *fleet) {
        return Err(invalid(&format_args!("it is of fleet {sent}, not {fleet}")));
    }
    Ok(chain)
}

pub(crate) fn rolled_back((epoch, seq): (Epoch, u64)) -> ClientError {
    ClientError::Context(format!(
        "this device has seen change {seq} of epoch {epoch}, and the node that answers has an \
         older roster"
    ))
}

#[cfg(test)]
mod tests {
    use roost_types::{OperationId, UnixMillis};

    use super::*;

    #[test]
    fn a_client_that_never_ends_does_not_remember_everything() {
        let mut learned = Learned::default();
        for n in 0..3 * MAX_HOSTS as u64 {
            let hosted = Hosted::Operation(OperationId::new(UnixMillis(n), [0; 10]));
            learned.remember(hosted.clone(), NodeId::new([1; 16]));
            assert!(learned.hosts.contains_key(&hosted));
            let vm = VmId::new(UnixMillis(n), [0; 10]);
            learned.remember_owner(vm, FleetId::new([2; 16]), NodeId::new([1; 16]), Epoch(1));
            assert!(learned.owners.contains_key(&vm));
        }
        assert!(learned.hosts.len() <= MAX_HOSTS);
        assert_eq!(learned.owners.len(), MAX_HOSTS);
    }
}
