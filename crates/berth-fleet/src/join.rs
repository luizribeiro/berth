//! Moves this node into the fleet that invited it. Its VMs stay and keep running.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    net::IpAddr,
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};

use async_trait::async_trait;
use berth_api::{
    AcceptInvite, NoPath, NoQuery, Problem, ProblemCode, RosterPage, ops::INVITE_ACCEPT,
};
use berth_auth::{Signed, Signer as _, SoftwareKey};
use berth_client::{Client, ClientError, ConnectOptions};
use berth_fleet_core::{ChainStore, InviteAccept, InviteKind, InviteToken, RelayRecord, Roster};
use berth_service::projects::ProjectsAfterJoin;
use berth_store::Expect;
use berth_transport::{DialError, is_not_a_member};
use berth_types::Name;
use http::Uri;
use tokio::time::sleep;
use zeroize::Zeroizing;

use crate::{
    FleetNode,
    errors::{internal, roster_problem},
    genesis::{host_facts, own_addresses},
    peers::address,
    records::UsedInvite,
    replica::Live,
};

const MAX_TOKEN_FILE: u64 = 64 << 10;

/// Reaches the home node of another fleet, which knows nothing of this node but the invite.
#[async_trait]
pub trait Door: Send + Sync {
    async fn knock(
        &self,
        invite: &InviteToken,
        accept: AcceptInvite,
    ) -> Result<RosterPage, Problem>;
}

pub struct Network {
    /// Addresses of relays, by host name, that hold for this node only.
    pub hints: BTreeMap<String, Vec<IpAddr>>,
}

/// The fleet says the same to everybody, but the same relay can have another address from here.
pub fn with_hints(mut relay: RelayRecord, hints: &BTreeMap<String, Vec<IpAddr>>) -> RelayRecord {
    let url: Option<Uri> = relay.url.parse().ok();
    let host = url.and_then(|url| url.host().map(str::to_ascii_lowercase));
    if let Some(addresses) = host.and_then(|host| hints.get(&host)) {
        relay.host_hints.clone_from(addresses);
    }
    relay
}

impl Network {
    fn as_seen_from_here(&self, invite: &InviteToken) -> InviteToken {
        let mut invite = invite.clone();
        for relays in [&mut invite.relays, &mut invite.home.relays] {
            let known = std::mem::take(relays).into_iter();
            *relays = known.map(|relay| with_hints(relay, &self.hints)).collect();
        }
        invite
    }
}

#[async_trait]
impl Door for Network {
    async fn knock(
        &self,
        invite: &InviteToken,
        accept: AcceptInvite,
    ) -> Result<RosterPage, Problem> {
        let answer = async {
            let invite = self.as_seen_from_here(invite);
            let client = Client::invited(&invite, ConnectOptions::default()).await?;
            (client.call(&INVITE_ACCEPT, NoPath {}, NoQuery {}, accept)).await
        };
        answer.await.map_err(why_not)
    }
}

fn why_not(error: ClientError) -> Problem {
    match error {
        ClientError::Api(problem) => *problem,
        // The home node reads the invite before it takes the connection.
        ClientError::Dial(DialError::NotAdmitted(why)) => Problem::new(ProblemCode::Forbidden, why),
        error => Problem::new(ProblemCode::HomeUnreachable, error.to_string()),
    }
}

fn unusable(what: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Unprocessable, what)
}

pub fn parse_token(text: &str) -> Result<InviteToken, Problem> {
    text.parse()
        .map_err(|error: berth_types::ParseError| unusable(error.to_string()))
}

impl FleetNode {
    /// A node takes no other nodes along, and leaves none behind that count on it.
    fn check_alone(&self, live: &Live) -> Result<(), Problem> {
        let me = &self.deps.node.id;
        let has_others = live.roster.nodes().any(|node| node.id != *me);
        if live.roster.node(me).is_some() && has_others {
            let detail = "this node is in a fleet with other nodes";
            return Err(Problem::new(ProblemCode::Conflict, detail)
                .with_hint("remove it from that fleet first"));
        }
        Ok(())
    }

    /// Whether the home node of this fleet has removed this node, which was off and cannot hear of it
    /// any more: no node of the fleet talks to one that is not in it.
    async fn is_sent_away(&self, roster: &Roster) -> bool {
        let (Some(home), Ok(dialer)) = (roster.node(&roster.home()), self.deps.late.dialer())
        else {
            return false;
        };
        if home.id == self.deps.node.id {
            return false;
        }
        let dialed = dialer.dial(&address(roster, home)).await;
        let Err(DialError::NotAdmitted(why)) = dialed else {
            return false;
        };
        tracing::info!(home = %home.name, why, "refused by this node's fleet");
        is_not_a_member(&why)
    }

    pub(crate) async fn join_fleet(
        self: &Arc<Self>,
        token: InviteToken,
        name: Option<Name>,
    ) -> Result<(), Problem> {
        let before = self.replica.now();
        let mut sent_away_at = None;
        if let Err(has_others) = self.check_alone(&before) {
            if !self.is_sent_away(&before.roster).await {
                return Err(has_others);
            }
            sent_away_at = Some(before.roster.head());
        }
        let key = SoftwareKey::from_secret(token.secret.expose())
            .map_err(|_| unusable("the invite has no valid key"))?;
        // Only the fleet can tell whether the invite is good, and it will.
        let grant = token.grant.peek_unverified()?;
        if !matches!(grant.kind, InviteKind::Node { .. }) {
            return Err(unusable("the invite is for a device and not for a node"));
        }
        if grant.key != key.public() {
            return Err(unusable("the invite has the key of another invite"));
        }
        let node = &self.deps.node;
        let accept = InviteAccept {
            invite: grant.id,
            name: name.unwrap_or_else(|| node.name.clone()),
            sign_key: node.signer.public(),
            transport_key: Some(node.transport_key),
            arch: Some(host_facts(&self.deps).await?.arch),
        };
        let accept = AcceptInvite {
            invite: token.grant.clone(),
            accept: Signed::sign(&accept, &key).map_err(|error| internal(error.to_string()))?,
            addrs: own_addresses(&self.deps),
        };
        let page = self.door.knock(&token, accept).await?;
        let chain = ChainStore::load(page.genesis, page.changes, page.tombstones, None)
            .map_err(roster_problem)?;
        // The id of a fleet is the digest of its first link, so nobody else can answer for it.
        let roster = chain.roster();
        let is_in = (roster.node(&node.id)).is_some_and(|own| {
            own.sign_key == node.signer.public() && own.transport_key == node.transport_key
        });
        if roster.fleet_id() != grant.fleet || !is_in {
            return Err(internal("the home node answered with another fleet"));
        }
        let used = UsedInvite { id: grant.id };
        if self.replica.roster().fleet_id() == grant.fleet {
            // It was removed from this fleet and still follows its changes, so the one that lets it
            // back in may be here already.
            let (changes, tombstones) = (chain.changes().to_vec(), chain.tombstones().cloned());
            if let Some(error) = self.take_in(changes, tombstones.collect()).await? {
                return Err(roster_problem(error));
            }
            let stored = (self.deps.store).write(move |tx| tx.put(&used, Expect::Any).map(drop));
            return Ok(stored.await?);
        }
        let this = self.clone();
        let (vms, storage) = (self.deps.late.vms()?, self.deps.late.storage()?);
        self.replica
            .move_to(
                move |live| {
                    // Another invite may have been faster, also one of the same fleet.
                    if sent_away_at == Some(live.roster.head()) {
                        return Ok(());
                    }
                    this.check_alone(live)
                },
                chain,
                move |tx, before, after| {
                    let mut projects = ProjectsAfterJoin::new(before, after);
                    vms.join_fleet(tx, &mut projects)?;
                    storage.join_fleet(tx, &mut projects)?;
                    projects.check()?;
                    tx.put(&used, Expect::Any).map(drop)
                },
            )
            .await
    }

    /// A node that has an owner, or that has ever been with others, chooses its fleet itself.
    fn is_untouched(&self, live: &Live) -> bool {
        let own_key = self.deps.node.signer.public();
        let founder = (live.chain.genesis().peek_unverified())
            .is_ok_and(|genesis| genesis.authority == own_key);
        founder && !self.is_claimed(&live.roster) && self.check_alone(live).is_ok()
    }

    async fn join_by_file(self: &Arc<Self>, path: &Path) -> Result<(), Problem> {
        if !self.is_untouched(&self.replica.now()) {
            return Ok(());
        }
        let text = read_token(path).map_err(|error| {
            let detail = format!("cannot read {}: {error}", path.display());
            Problem::new(ProblemCode::Unavailable, detail)
        })?;
        let token = parse_token(&text)?;
        let id = token.grant.peek_unverified()?.id.to_string();
        let used = self.deps.store.read(move |tx| tx.get::<UsedInvite>(&id));
        if used.await?.is_some() {
            return Ok(());
        }
        self.join_fleet(token, None).await
    }
}

fn read_token(path: &Path) -> io::Result<Zeroizing<String>> {
    let mut text = Zeroizing::new(String::new());
    let mut file = File::open(path)?.take(MAX_TOKEN_FILE);
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Joins with the invite in the configured file. The home node may start later than this one, and
/// the file may be replaced, so this goes on until it succeeds.
pub async fn join_from_file(node: Weak<FleetNode>) {
    let mut wait = Duration::from_secs(1);
    loop {
        let Some(node) = node.upgrade() else { return };
        let Some(path) = node.deps.config.fleet.join_token_file.clone() else {
            return;
        };
        let Err(problem) = node.join_by_file(&path).await else {
            return;
        };
        tracing::warn!(detail = %problem.detail, "cannot join the fleet yet");
        drop(node);
        sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_node_that_refuses_is_not_called_unreachable() {
        let spent = "the invite was already used".to_owned();
        let refused = why_not(ClientError::Dial(DialError::NotAdmitted(spent.clone())));
        assert_eq!(
            (refused.code, refused.detail),
            (ProblemCode::Forbidden, spent)
        );
        let lost = why_not(ClientError::Dial(DialError::Timeout));
        assert_eq!(lost.code, ProblemCode::HomeUnreachable);
    }

    #[test]
    fn the_address_of_a_relay_can_be_another_one_from_here() {
        let relay = |url: &str| RelayRecord {
            name: "main".parse().unwrap(),
            url: url.to_owned(),
            host_hints: vec!["127.0.0.1".parse().unwrap()],
            node: None,
            disabled: false,
        };
        let here: Vec<IpAddr> = vec!["10.0.2.2".parse().unwrap()];
        let hints = BTreeMap::from([("relay.example.net".to_owned(), here.clone())]);
        for url in [
            "https://relay.example.net",
            "https://relay.example.net:8443/",
            "https://Relay.Example.Net/",
        ] {
            assert_eq!(with_hints(relay(url), &hints).host_hints, here, "{url}");
        }
        for url in ["https://other.example.net", "not a url"] {
            assert_eq!(with_hints(relay(url), &hints), relay(url));
        }
    }
}
