use std::collections::BTreeMap;

use roost_fleet_core::{ChainStore, RosterOp};
use roost_types::{Epoch, Generation, Manager, Name, NodeId, UnixMillis};

/// When a node or a relay was written, and by which manager. The roster has nothing of that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub created: UnixMillis,
    pub times: u64,
    pub managed_by: Option<Manager>,
    epoch: Epoch,
    seq: u64,
}

impl Written {
    /// Changes with every write, also if the object was removed in between.
    pub fn version(&self) -> String {
        format!("{}-{}", self.epoch.0, self.seq)
    }

    pub fn generation(&self) -> Generation {
        Generation(self.times)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    pub nodes: BTreeMap<NodeId, Written>,
    pub relays: BTreeMap<Name, Written>,
}

impl History {
    pub fn of(chain: &ChainStore) -> Self {
        let mut history = Self::default();
        // Every signature was checked when the change came into the chain.
        if let Ok(genesis) = chain.genesis().peek_unverified() {
            let founded = Written {
                created: genesis.created,
                times: 1,
                managed_by: None,
                epoch: Epoch(0),
                seq: 0,
            };
            history.nodes.insert(genesis.home.id, founded);
        }
        for change in chain.changes() {
            let Ok(change) = change.peek_unverified() else {
                continue;
            };
            let mut first = Written {
                created: change.at,
                times: 0,
                managed_by: None,
                epoch: change.epoch,
                seq: change.seq,
            };
            let written = match change.op {
                RosterOp::AddNode { record, .. } => {
                    history.nodes.insert(record.id, first.clone());
                    history.nodes.get_mut(&record.id)
                }
                RosterOp::SetNode {
                    node, managed_by, ..
                } => {
                    first.managed_by = managed_by;
                    history.nodes.get_mut(&node)
                }
                RosterOp::SetRelay { relay, managed_by } => {
                    first.managed_by = managed_by;
                    let entry = history.relays.entry(relay.name);
                    Some(entry.or_insert_with(|| first.clone()))
                }
                RosterOp::DropRelay { name } => {
                    history.relays.remove(&name);
                    None
                }
                _ => None,
            };
            if let Some(written) = written {
                *written = Written {
                    created: written.created,
                    times: written.times + 1,
                    ..first
                };
            }
        }
        history
    }
}
