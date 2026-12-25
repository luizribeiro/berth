//! Changes by an authority that must reach the fleet even if some of its nodes are in the wrong
//! hands. The node that answers first can be the stolen one, so every node is asked and told
//! directly, and none of them speaks for the others.

use std::{collections::BTreeSet, time::Duration};

use berth_api::{AppendChange, NoPath, NoQuery, RosterHead, ops::ROSTER_APPEND};
use berth_auth::{NodeRef, Signed};
use berth_fleet_core::{ChainStore, Change, RosterError, follow};
use berth_types::NodeId;
use futures_util::future::join_all;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use crate::{Client, ClientError, route::rolled_back};

/// How long one node may hold up what the others have to say.
const PATIENCE: Duration = Duration::from_secs(10);

/// What the nodes know together.
#[derive(Debug)]
pub struct Survey {
    pub chain: ChainStore,
    /// The members that answered. Empty on a socket, which leads to one node only.
    pub answered: Vec<NodeId>,
    /// The members that did not. A change that only one of these has is not in `chain`.
    pub silent: Vec<(NodeId, ClientError)>,
}

/// Who took what an authority signed.
#[derive(Debug, Default)]
pub struct Told {
    pub accepted: Vec<NodeId>,
    pub refused: Vec<(NodeId, ClientError)>,
}

impl Client {
    /// Asks every node for the roster and follows their changes by the rules of the nodes. Fails
    /// with [`ClientError::Disputed`] if they contradict each other. If this client asks one
    /// chosen node, then only the word of that node counts.
    pub async fn survey(&self) -> Result<Survey, ClientError> {
        let Some(context) = self.context() else {
            return Ok(Survey {
                chain: self.chain().await?,
                answered: Vec::new(),
                silent: Vec::new(),
            });
        };
        let believed = self.options().node;
        let mut chain: Option<ChainStore> = None;
        let (mut answered, mut silent) = (Vec::new(), Vec::new());
        let mut asked = BTreeSet::new();
        let mut next: Vec<_> = context.nodes.iter().map(|node| node.node).collect();
        next.extend(believed);
        // The second round is for nodes that joined after this device last saw the roster.
        for _ in 0..2 {
            next.retain(|node| asked.insert(*node));
            // A node that is behind is no danger here, because the others are asked as well.
            let ask = async |client: Client| client.since(None).chain().await;
            for (node, reply) in self.each(&next, ask).await {
                let other = match reply {
                    Ok(other) => other,
                    Err(error) if believed == Some(node) => return Err(error),
                    Err(error) => {
                        silent.push((node, error));
                        continue;
                    }
                };
                answered.push(node);
                if believed.is_some_and(|believed| believed != node) {
                    continue;
                }
                chain = Some(match chain {
                    None => other,
                    Some(chain) => merge(&chain, &other)
                        .map_err(|error| ClientError::Disputed(node, error.to_string()))?,
                });
            }
            let known = chain.iter().flat_map(|chain| chain.roster().nodes());
            next = known.map(|node| node.id).collect();
        }
        let Some(chain) = chain else {
            let first = silent.into_iter().next().map(|(_, error)| error);
            return Err(first.unwrap_or_else(|| ClientError::Context("it has no nodes".into())));
        };
        let (epoch, seq, _) = chain.roster().head();
        if let Some(seen) = self.seen().filter(|seen| (epoch, seq) < *seen) {
            return Err(rolled_back(seen));
        }
        let is_member = |node: &NodeId| chain.roster().node(node).is_some();
        answered.retain(is_member);
        silent.retain(|(node, _)| is_member(node));
        Ok(Survey {
            chain,
            answered,
            silent,
        })
    }

    /// Gives these records, in this order, to every node that answered except one. Fails if nobody
    /// takes them.
    pub async fn tell(
        &self,
        survey: &Survey,
        except: Option<NodeId>,
        records: &[AppendChange],
    ) -> Result<Told, ClientError> {
        let append = async |client: Client| {
            for record in records {
                client.append(record).await?;
            }
            Ok(())
        };
        if self.context().is_none() {
            append(self.clone()).await?;
            return Ok(Told::default());
        }
        let nodes: Vec<_> = (survey.answered.iter().copied())
            .filter(|node| Some(*node) != except)
            .collect();
        let mut told = Told::default();
        for (node, reply) in self.each(&nodes, append).await {
            match reply {
                Ok(()) => told.accepted.push(node),
                Err(error) => told.refused.push((node, error)),
            }
        }
        if told.accepted.is_empty() {
            let first = told.refused.into_iter().next().map(|(_, error)| error);
            return Err(first.unwrap_or_else(|| {
                ClientError::Context("no other node answers that could pass it on".into())
            }));
        }
        Ok(told)
    }

    /// Hands over something that an authority signed. A reply that does not account for a change is
    /// an error.
    pub async fn append(&self, record: &AppendChange) -> Result<RosterHead, ClientError> {
        let head = (self.call(&ROSTER_APPEND, NoPath {}, NoQuery {}, record.clone())).await?;
        if let AppendChange::Change(change) = record {
            let signed = change
                .peek_unverified()
                .map_err(|error| ClientError::Reply(error.to_string()))?;
            let (expected, got) = ((signed.epoch, signed.seq), (head.epoch, head.seq));
            // The node may have added more changes after this one.
            if got < expected || (got == expected && head.head != change.digest()) {
                return Err(ClientError::Reply(
                    "the node took the change, and its roster does not have it".into(),
                ));
            }
        }
        Ok(head)
    }

    /// Waits until this node itself shows a roster with the change, and returns that. A node that
    /// was behind gets it from the others.
    pub async fn settled(
        &self,
        node: NodeId,
        change: &Signed<Change>,
        limit: Duration,
    ) -> Result<ChainStore, ClientError> {
        let deadline = Instant::now() + limit;
        let client = match self.context() {
            Some(_) => self.at(&NodeRef::Id(node)).await?,
            None => self.clone(),
        };
        let client = client.since(None);
        let signed = change
            .peek_unverified()
            .map_err(|error| ClientError::Reply(error.to_string()))?;
        loop {
            match timeout_at(deadline, client.chain()).await {
                Err(_) => return Err(ClientError::Timeout),
                Ok(Ok(chain)) => {
                    let there = chain.after(signed.seq.saturating_sub(1)).first();
                    if there.is_some_and(|there| there.digest() == change.digest()) {
                        return Ok(chain);
                    }
                }
                Ok(Err(error)) if error.is_transient() => {}
                Ok(Err(error)) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(ClientError::Timeout);
            }
            sleep_until(deadline.min(Instant::now() + Duration::from_millis(500))).await;
        }
    }

    /// Runs a request at each of these nodes at the same time.
    async fn each<T>(
        &self,
        nodes: &[NodeId],
        request: impl AsyncFn(Client) -> Result<T, ClientError>,
    ) -> Vec<(NodeId, Result<T, ClientError>)> {
        let limit = self.options().timeout.unwrap_or(PATIENCE).min(PATIENCE);
        let one = async |node: NodeId| {
            let reply = async { request(self.at(&NodeRef::Id(node)).await?).await };
            let reply = timeout(limit, reply).await;
            (node, reply.unwrap_or(Err(ClientError::Timeout)))
        };
        join_all(nodes.iter().map(|node| one(*node))).await
    }
}

/// What two nodes would agree on if they talked to each other.
fn merge(one: &ChainStore, other: &ChainStore) -> Result<ChainStore, RosterError> {
    let (mut one, mut other) = (one.clone(), other.clone());
    let tombstones: Vec<_> = one
        .tombstones()
        .chain(other.tombstones())
        .cloned()
        .collect();
    for tombstone in tombstones {
        // Each has its own already, and one of an authority that is gone counts for nobody else.
        let _ = one.bury(tombstone.clone());
        let _ = other.bury(tombstone);
    }
    let of_other = follow(&other, one.changes())?;
    let of_one = follow(&one, other.changes())?;
    // One that stops early knows a reason not to trust the rest, and so will every node.
    Ok(match of_other.stopped {
        Some(_) => of_other.chain,
        None => of_one.chain,
    })
}
