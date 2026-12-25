use std::collections::BTreeSet;

use berth_api::Problem;
use berth_auth::Signed;
use berth_fleet_core::{Assurance, ChainStore, Genesis, NodeRecord, RosterOp};
use berth_privd_proto::{CoreRequest, HostFactsRaw, HostReply};
use berth_service::Deps;
use berth_store::Expect;
use berth_types::{Labels, NodeId};

use crate::{errors::internal, records::GenesisRecord};

pub async fn host_facts(deps: &Deps) -> Result<HostFactsRaw, Problem> {
    match deps.host.call(CoreRequest::Facts.into()).await {
        Ok(HostReply::Facts(facts)) => Ok(facts),
        Ok(_) => Err(internal("the host answered another question")),
        Err(refusal) => Err(internal(refusal.message)),
    }
}

/// Where others can try to reach this node. An address that means every interface helps nobody.
pub fn own_addresses(deps: &Deps) -> Vec<std::net::SocketAddr> {
    let listen = deps.config.listen.iroh.into_iter();
    listen
        .filter(|address| !address.ip().is_unspecified() && address.port() != 0)
        .collect()
}

/// Starts a fleet of one, whose only authority is the node itself until somebody claims it.
pub async fn found(deps: &Deps) -> Result<Signed<Genesis>, Problem> {
    let arch = host_facts(deps).await?.arch;
    let (node, now) = (&deps.node, deps.clock.now());
    let genesis = Genesis {
        salt: rand::random(),
        created: now,
        authority: node.signer.public(),
        assurance: Assurance::Software,
        home: NodeRecord {
            id: node.id,
            name: node.name.clone(),
            sign_key: node.signer.public(),
            transport_key: node.transport_key,
            arch,
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
            addrs: own_addresses(deps),
            joined: now,
        },
    };
    let genesis =
        Signed::sign(&genesis, &*node.signer).map_err(|error| internal(error.to_string()))?;
    let record = GenesisRecord {
        genesis: genesis.clone(),
    };
    deps.store
        .write(move |tx| tx.put(&record, Expect::Absent))
        .await?;
    Ok(genesis)
}

/// Other nodes know this one by both of its keys. A node that was removed is in no roster, and goes
/// on alone with the VMs that it has.
pub fn check_identity(deps: &Deps, chain: &ChainStore) -> Result<(), Problem> {
    let (me, roster) = (deps.node.id, chain.roster());
    match roster.node(&me) {
        Some(node) if node.transport_key != deps.node.transport_key => Err(internal(
            "this node's keys are not those that its fleet knows; restore the files that belong \
             to its database",
        )),
        Some(_) => Ok(()),
        None if has_had(chain, me) => {
            tracing::warn!(fleet = %roster.fleet_id(), "this node was removed from its fleet");
            Ok(())
        }
        None => Err(internal(
            "the stored fleet has never had this node; restore the files that belong to its \
             database",
        )),
    }
}

fn has_had(chain: &ChainStore, node: NodeId) -> bool {
    let founder = chain.genesis().peek_unverified();
    let added = |op: &RosterOp| matches!(op, RosterOp::AddNode { record, .. } if record.id == node);
    founder.is_ok_and(|genesis| genesis.home.id == node)
        || (chain.changes().iter())
            .filter_map(|change| change.peek_unverified().ok())
            .any(|change| added(&change.op))
}
