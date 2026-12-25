//! Nodes, their settings and the relays, as objects of the API.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use berth_api::{
    Applied, Isolation, Kind, Metadata, NoStatus, Node, NodeSettings, NodeSettingsObject, NodeSpec,
    NodeStatus, Problem, ProblemCode, PutRequest, Relay, RelaySpec, Resource,
};
use berth_auth::{NodeRef, Permit, check_node_change};
use berth_caps::{Cap, Offer};
use berth_fleet_core::{AdvertFacts, NodeRecord, RelayRecord, Roster, RosterOp};
use berth_privd_proto::HostMode;
use berth_service::{About, WriteOptions};
use berth_store::Expect;
use berth_transport::PathInfo;
use berth_types::{Generation, Labels, Name, NodeId, Reach};
use tokio::task::spawn_blocking;

use crate::{
    FleetNode,
    appliance::{STATUS_FILE, read_status},
    errors::internal,
    genesis::host_facts,
    history::Written,
    membership::{Draft, origin},
    peers::Seen,
    records::{ManagerRecord, ONLY, SettingsRecord, forget},
    replica::Live,
    routing::FANOUT,
};

fn node_key(node: &NodeId) -> String {
    format!("node/{node}")
}

fn relay_key(relay: &Name) -> String {
    format!("relay/{relay}")
}

fn missing(what: &str, name: &dyn std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::NotFound, format!("there is no {what} {name}"))
}

/// What is written next to a change of an object that the chain has no manager for.
fn keep_manager(draft: &mut Draft, object: String, manager: Option<Name>) {
    draft.also = Some(Box::new(move |tx| match manager {
        Some(manager) => tx
            .put(&ManagerRecord { object, manager }, Expect::Any)
            .map(drop),
        None => forget::<ManagerRecord>(tx, &object),
    }));
}

struct Identity {
    id: String,
    name: Name,
    labels: Labels,
    managed_by: Option<Name>,
}

fn metadata(identity: Identity, written: Option<&Written>) -> Metadata {
    Metadata {
        id: identity.id,
        name: identity.name,
        project: None,
        project_id: None,
        labels: identity.labels,
        generation: written.map(Written::generation).unwrap_or_default(),
        resource_version: written.map(Written::version).unwrap_or_default(),
        managed_by: identity.managed_by,
        created_at: written.map(|written| written.created).unwrap_or_default(),
        owner: None,
        partial: false,
    }
}

fn node_object(
    record: &NodeRecord,
    written: Option<&Written>,
    managed_by: Option<Name>,
    status: NodeStatus,
) -> Node {
    let identity = Identity {
        id: record.id.to_string(),
        name: record.name.clone(),
        labels: record.labels.clone(),
        managed_by,
    };
    Resource {
        kind: Kind::Node,
        metadata: metadata(identity, written),
        spec: NodeSpec {
            pools: record.pools.clone(),
            explicit_only: record.explicit_only,
        },
        status,
    }
}

fn relay_object(
    roster: &Roster,
    record: &RelayRecord,
    written: Option<&Written>,
    managed_by: Option<Name>,
) -> Relay {
    let identity = Identity {
        id: record.name.to_string(),
        name: record.name.clone(),
        labels: Labels::default(),
        managed_by,
    };
    let node = record.node.and_then(|node| roster.node(&node));
    Resource {
        kind: Kind::Relay,
        metadata: metadata(identity, written),
        spec: RelaySpec {
            url: record.url.clone(),
            host_hints: record.host_hints.clone(),
            node: node.map(|node| node.name.clone()),
            disabled: record.disabled,
        },
        status: NoStatus {},
    }
}

/// Of all the backends of a node. One that cannot keep a guest from anything can still let it reach
/// everything.
fn guest_reach(facts: &AdvertFacts) -> BTreeSet<Reach> {
    let of = |offer: &Offer| {
        let has = |cap, reach| offer.caps.contains(&cap).then_some(reach);
        let internet = has(Cap::ReachInternet, Reach::Internet);
        [internet, has(Cap::ReachLan, Reach::Lan), Some(Reach::All)]
    };
    facts.offers.iter().flat_map(of).flatten().collect()
}

impl FleetNode {
    pub(crate) fn find_node(&self, node: &NodeRef) -> Result<NodeId, Problem> {
        let me = self.deps.node.id;
        // A node that was removed is in no roster, and its own administrator still runs it.
        if *node == NodeRef::Id(me) {
            return Ok(me);
        }
        let live = self.replica.now();
        let known = live.facts.values().find(|known| match node {
            NodeRef::Id(id) => known.id == *id,
            NodeRef::Name(name) => known.name == *name,
        });
        known
            .map(|known| known.id)
            .ok_or_else(|| missing("node", node))
    }

    async fn manager(&self, key: String) -> Result<Option<Name>, Problem> {
        let row = self
            .deps
            .store
            .read(move |tx| tx.get::<ManagerRecord>(&key));
        Ok(row.await?.map(|row| row.record.manager))
    }

    async fn own_status(&self, live: &Live) -> Result<NodeStatus, Problem> {
        let me = self.deps.node.id;
        let host = host_facts(&self.deps).await?;
        let facts = self.own_facts().await?;
        let (isolation, os) = match self.deps.host.mode() {
            HostMode::System => {
                let os = spawn_blocking(|| read_status(Path::new(STATUS_FILE)));
                let os = os.await.map_err(|error| internal(error.to_string()))?;
                (Isolation::PerVmUid, os)
            }
            HostMode::User => (Isolation::User, None),
        };
        Ok(NodeStatus {
            id: me,
            home: live.roster.home() == me,
            online: true,
            arch: host.arch,
            kernel: host.kernel,
            guest_reach: guest_reach(&facts),
            version: facts.version,
            capacity: facts.capacity,
            free: facts.free,
            cpu: facts.cpu,
            virtual_machine: facts.virtual_machine,
            offers: facts.offers,
            isolation,
            outdated: live.outdated,
            host_config: Some(self.deps.config.view()),
            os,
            problem: None,
            path: Some("local".to_owned()),
            last_seen: Some(self.deps.clock.now()),
        })
    }

    /// What this node knows of another one, which may be old or nothing.
    fn status_of(live: &Live, record: &NodeRecord, seen: Seen) -> NodeStatus {
        let facts = seen.facts;
        NodeStatus {
            id: record.id,
            home: live.roster.home() == record.id,
            online: seen.online,
            arch: record.arch,
            kernel: String::new(),
            guest_reach: guest_reach(&facts),
            version: facts.version,
            capacity: facts.capacity,
            free: facts.free,
            cpu: facts.cpu,
            virtual_machine: facts.virtual_machine,
            offers: facts.offers,
            isolation: Isolation::Unknown,
            outdated: false,
            host_config: None,
            os: None,
            problem: None,
            path: seen.path.map(|path| match path {
                PathInfo::Local => "local".to_owned(),
                PathInfo::Direct => "direct".to_owned(),
                PathInfo::Relay { .. } => "relay".to_owned(),
            }),
            last_seen: seen.at,
        }
    }

    async fn view_node(&self, live: &Live, record: &NodeRecord) -> Result<Node, Problem> {
        let status = if record.id == self.deps.node.id {
            self.own_status(live).await?
        } else {
            Self::status_of(live, record, self.peers.seen(&record.id))
        };
        self.object_of(live, record, status).await
    }

    async fn object_of(
        &self,
        live: &Live,
        record: &NodeRecord,
        status: NodeStatus,
    ) -> Result<Node, Problem> {
        let manager = self.manager(node_key(&record.id)).await?;
        let written = live.history().nodes.get(&record.id);
        Ok(node_object(record, written, manager, status))
    }

    pub(crate) async fn list_nodes(&self, local: bool) -> Result<Vec<Node>, Problem> {
        let live = self.replica.now();
        let mut nodes = Vec::new();
        for record in live.roster.nodes() {
            if !local || record.id == self.deps.node.id {
                nodes.push(self.view_node(&live, record).await?);
            }
        }
        Ok(nodes)
    }

    /// Asks the node, because it knows best how it is.
    pub(crate) async fn show_node(&self, node: NodeId) -> Result<Node, Problem> {
        if node == self.deps.node.id {
            return self.known_node(node).await;
        }
        let (news, _) = self.facts_of(&self.peers.node(&node)?, FANOUT).await;
        let mut seen = self.peers.seen(&node);
        let problem = match news {
            Ok(facts) => {
                let has_offers = !facts.offers.is_empty();
                // What was seen has the highest number of all adverts. That can be an older one, if the
                // clock of the node was set back since.
                seen.facts = facts;
                (!has_offers).then(|| AdvertFacts::NO_OFFERS.to_owned())
            }
            Err(why) => Some(why),
        };
        let live = self.replica.now();
        let record = live.roster.node(&node);
        let record = record.ok_or_else(|| missing("node", &node))?;
        let status = NodeStatus {
            problem,
            ..Self::status_of(&live, record, seen)
        };
        self.object_of(&live, record, status).await
    }

    async fn known_node(&self, node: NodeId) -> Result<Node, Problem> {
        let live = self.replica.now();
        let record = live.roster.node(&node);
        self.view_node(&live, record.ok_or_else(|| missing("node", &node))?)
            .await
    }

    pub(crate) async fn write_node(
        self: &Arc<Self>,
        permit: &Permit,
        put: PutRequest<NodeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Node>, Problem> {
        let node = permit.node_id()?;
        let _writing = self.writing.lock().await;
        let managed_by = self.manager(node_key(&node)).await?;
        let origin = origin(self.deps.node.id, permit, options.proof.as_ref())?;
        let asker = permit.principal().cloned();
        let dry_run = options.dry_run;
        let written = self.at_home(move |this, live, draft| {
            let before = live.roster.node(&node);
            let before = before.ok_or_else(|| missing("node", &node))?.clone();
            let version = live.history().nodes.get(&node).map(Written::version);
            options.check_version(version.as_deref())?;
            let manager = options.manager_after(Some(managed_by.as_ref()))?;
            let mut after = before.clone();
            if !options.release {
                after.labels = put.labels;
                after.pools = put.spec.pools;
                after.explicit_only = put.spec.explicit_only;
            }
            if after != before {
                let now = this.deps.clock.now();
                let auth = live.roster.auth(this.deps.node.id, now);
                let asker = asker.ok_or_else(|| internal("nobody asks for this change"))?;
                check_node_change(&auth, &asker, &before.facts(), &after.facts())?;
                let op = RosterOp::SetNode {
                    node,
                    name: after.name.clone(),
                    labels: after.labels.clone(),
                    pools: after.pools.clone(),
                    explicit_only: after.explicit_only,
                };
                this.sign_change(&mut draft.chain, op, origin)?;
            }
            let changed = after != before || manager != managed_by;
            if dry_run {
                draft.chain = live.chain.clone();
            } else if manager != managed_by {
                keep_manager(draft, node_key(&node), manager.clone());
            }
            Ok((changed, after, manager))
        });
        let (changed, after, manager) = written.await?;
        let mut object = self.known_node(node).await?;
        // A dry run shows what would be there.
        object.metadata.labels = after.labels;
        object.metadata.managed_by = manager;
        object.spec = NodeSpec {
            pools: after.pools,
            explicit_only: after.explicit_only,
        };
        Ok(Applied { changed, object })
    }

    pub(crate) async fn drop_node(
        self: &Arc<Self>,
        permit: &Permit,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        let node = permit.node_id()?;
        let _writing = self.writing.lock().await;
        let managed_by = self.manager(node_key(&node)).await?;
        let origin = origin(self.deps.node.id, permit, options.proof.as_ref())?;
        let removed = self.at_home(move |this, live, draft| {
            if live.roster.node(&node).is_none() {
                return Err(missing("node", &node));
            }
            let version = live.history().nodes.get(&node).map(Written::version);
            options.check_version(version.as_deref())?;
            let manager = options.manager_after(Some(managed_by.as_ref()))?;
            if !options.release {
                this.sign_change(&mut draft.chain, RosterOp::RemoveNode { node }, origin)?;
            }
            if options.dry_run {
                draft.chain = live.chain.clone();
            } else {
                keep_manager(draft, node_key(&node), manager.filter(|_| options.release));
            }
            Ok(())
        });
        removed.await
    }

    async fn stored_settings(&self) -> Result<(Option<String>, SettingsRecord), Problem> {
        let row = self.deps.store.read(|tx| tx.get::<SettingsRecord>(ONLY));
        Ok(match row.await? {
            Some(row) => (Some(row.version.0.to_string()), row.record),
            None => (None, SettingsRecord::default()),
        })
    }

    pub(crate) async fn manager_of_settings(&self) -> Result<Option<Name>, Problem> {
        Ok(self.stored_settings().await?.1.managed_by)
    }

    fn settings_object(
        &self,
        version: Option<String>,
        record: SettingsRecord,
    ) -> NodeSettingsObject {
        let (me, roster) = (&self.deps.node, self.replica.roster());
        let name = roster.node(&me.id).map_or(&me.name, |record| &record.name);
        Resource {
            kind: Kind::NodeSettings,
            metadata: Metadata {
                id: me.id.to_string(),
                name: name.clone(),
                project: None,
                project_id: None,
                labels: Labels::default(),
                generation: record.generation,
                resource_version: version.unwrap_or_else(|| "0".to_owned()),
                managed_by: record.managed_by,
                created_at: record.created_at,
                owner: None,
                partial: false,
            },
            spec: record.settings,
            status: NoStatus {},
        }
    }

    fn check_is_me(&self, permit: &Permit) -> Result<(), Problem> {
        let node = permit.node_id()?;
        if node != self.deps.node.id {
            let detail = "a node keeps its settings itself";
            return Err(Problem::new(ProblemCode::Misdirected, detail).with_hint(node.to_string()));
        }
        Ok(())
    }

    pub(crate) async fn show_settings(
        &self,
        permit: &Permit,
    ) -> Result<NodeSettingsObject, Problem> {
        self.check_is_me(permit)?;
        let (version, record) = self.stored_settings().await?;
        Ok(self.settings_object(version, record))
    }

    pub(crate) async fn write_settings(
        &self,
        permit: &Permit,
        put: PutRequest<NodeSettings>,
        options: WriteOptions,
    ) -> Result<Applied<NodeSettingsObject>, Problem> {
        self.check_is_me(permit)?;
        if !put.labels.0.is_empty() {
            let detail = "settings have no labels; the node itself has some";
            return Err(Problem::new(ProblemCode::Unprocessable, detail));
        }
        let _writing = self.writing.lock().await;
        let (version, before) = self.stored_settings().await?;
        options.check_version(Some(version.as_deref().unwrap_or("0")))?;
        // The defaults were never written by anybody, so there is nothing to adopt.
        let current = version.as_ref().map(|_| before.managed_by.as_ref());
        let mut after = SettingsRecord {
            managed_by: options.manager_after(current)?,
            ..before.clone()
        };
        if !options.release && put.spec != before.settings {
            after.settings = put.spec;
            after.generation = Generation(before.generation.0 + 1);
        }
        if version.is_none() {
            after.created_at = self.deps.clock.now();
        }
        let changed =
            (&after.settings, &after.managed_by) != (&before.settings, &before.managed_by);
        if options.dry_run || !changed {
            let object = self.settings_object(version, after);
            return Ok(Applied { changed, object });
        }
        let record = after.clone();
        let version = (self.deps.store)
            .write(move |tx| tx.put(&record, Expect::Any))
            .await?;
        self.replica.set_settings(after.settings.clone());
        let object = self.settings_object(Some(version.0.to_string()), after);
        Ok(Applied { changed, object })
    }

    async fn view_relay(&self, live: &Live, record: &RelayRecord) -> Result<Relay, Problem> {
        let manager = self.manager(relay_key(&record.name)).await?;
        let written = live.history().relays.get(&record.name);
        Ok(relay_object(&live.roster, record, written, manager))
    }

    pub(crate) async fn list_relays(&self) -> Result<Vec<Relay>, Problem> {
        let live = self.replica.now();
        let mut relays = Vec::new();
        for record in live.roster.relays() {
            relays.push(self.view_relay(&live, record).await?);
        }
        Ok(relays)
    }

    pub(crate) async fn show_relay(&self, name: &Name) -> Result<Relay, Problem> {
        let live = self.replica.now();
        let record = relay_named(&live.roster, name).ok_or_else(|| missing("relay", name))?;
        self.view_relay(&live, record).await
    }

    pub(crate) async fn write_relay(
        self: &Arc<Self>,
        permit: &Permit,
        put: PutRequest<RelaySpec>,
        options: WriteOptions,
    ) -> Result<Applied<Relay>, Problem> {
        if !put.labels.0.is_empty() {
            let detail = "relays have no labels";
            return Err(Problem::new(ProblemCode::Unprocessable, detail));
        }
        let name = permit.relay_name()?.clone();
        let _writing = self.writing.lock().await;
        let managed_by = self.manager(relay_key(&name)).await?;
        let origin = origin(self.deps.node.id, permit, options.proof.as_ref())?;
        let written = self.at_home(move |this, live, draft| {
            let before = relay_named(&live.roster, &name);
            let history = live.history().relays.get(&name);
            options.check_version(history.map(Written::version).as_deref())?;
            let manager = options.manager_after(before.map(|_| managed_by.as_ref()))?;
            let spec = put.spec;
            let node = match &spec.node {
                Some(node) => {
                    let known = live.roster.nodes().find(|known| known.name == *node);
                    Some(known.ok_or_else(|| missing("node", node))?.id)
                }
                None => None,
            };
            let after = match before {
                Some(before) if options.release => before.clone(),
                _ => RelayRecord {
                    name: name.clone(),
                    url: spec.url,
                    host_hints: spec.host_hints,
                    node,
                    disabled: spec.disabled,
                },
            };
            let is_new = before != Some(&after);
            if is_new {
                this.sign_change(&mut draft.chain, RosterOp::SetRelay(after.clone()), origin)?;
            }
            let changed = is_new || manager != managed_by;
            if options.dry_run {
                draft.chain = live.chain.clone();
            } else if manager != managed_by {
                keep_manager(draft, relay_key(&name), manager.clone());
            }
            Ok((
                changed,
                relay_object(&live.roster, &after, history, manager),
            ))
        });
        let (changed, planned) = written.await?;
        let object = match self.show_relay(&planned.metadata.name).await {
            Ok(stored) if stored.spec == planned.spec => stored,
            _ => planned,
        };
        Ok(Applied { changed, object })
    }

    pub(crate) async fn drop_relay(
        self: &Arc<Self>,
        permit: &Permit,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        let name = permit.relay_name()?.clone();
        let _writing = self.writing.lock().await;
        let managed_by = self.manager(relay_key(&name)).await?;
        let origin = origin(self.deps.node.id, permit, options.proof.as_ref())?;
        let dropped = self.at_home(move |this, live, draft| {
            if relay_named(&live.roster, &name).is_none() {
                return Err(missing("relay", &name));
            }
            let version = live.history().relays.get(&name).map(Written::version);
            options.check_version(version.as_deref())?;
            let manager = options.manager_after(Some(managed_by.as_ref()))?;
            if !options.release {
                let op = RosterOp::DropRelay { name: name.clone() };
                this.sign_change(&mut draft.chain, op, origin)?;
            }
            if options.dry_run {
                draft.chain = live.chain.clone();
            } else {
                keep_manager(draft, relay_key(&name), manager.filter(|_| options.release));
            }
            Ok(())
        });
        dropped.await
    }
}

fn relay_named<'a>(roster: &'a Roster, name: &Name) -> Option<&'a RelayRecord> {
    roster.relays().find(|relay| relay.name == *name)
}
