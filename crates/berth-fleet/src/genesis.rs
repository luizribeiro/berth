use std::collections::BTreeSet;

use berth_api::{Problem, ProblemCode};
use berth_auth::Signed;
use berth_fleet_core::{Assurance, ChainStore, Genesis, NodeRecord};
use berth_privd_proto::{CoreRequest, HostReply};
use berth_service::Deps;
use berth_store::{Expect, Record};
use berth_types::Labels;
use serde::{Deserialize, Serialize};

const KEY: &str = "genesis";

/// The first link of the chain of the fleet that this node is in.
#[derive(Serialize, Deserialize)]
struct GenesisRecord {
    genesis: Signed<Genesis>,
}

impl Record for GenesisRecord {
    const KIND: &'static str = "fleet";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        KEY.to_owned()
    }
}

fn internal(what: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Internal, what)
}

pub async fn open(deps: &Deps) -> Result<ChainStore, Problem> {
    let stored = deps
        .store
        .read(|tx| tx.get::<GenesisRecord>(KEY))
        .await?
        .map(|stored| stored.record.genesis);
    let genesis = match stored {
        Some(genesis) => genesis,
        None => found(deps).await?,
    };
    let chain = ChainStore::load(genesis, Vec::new(), [], None)
        .map_err(|error| internal(format!("the stored fleet is not valid: {error}")))?;
    let known = chain.roster().node(&deps.node.id);
    if known.is_none_or(|node| node.transport_key != deps.node.transport_key) {
        return Err(internal(
            "this node's keys are not those that its fleet knows; restore the files that belong \
             to its database",
        ));
    }
    Ok(chain)
}

/// Starts a fleet of one, whose only authority is the node itself until somebody claims it.
async fn found(deps: &Deps) -> Result<Signed<Genesis>, Problem> {
    let reply = deps.host.call(CoreRequest::Facts.into()).await;
    let arch = match reply {
        Ok(HostReply::Facts(facts)) => facts.arch,
        Ok(_) => return Err(internal("the host answered another question")),
        Err(refusal) => return Err(internal(refusal.message)),
    };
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
            addrs: Vec::new(),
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
