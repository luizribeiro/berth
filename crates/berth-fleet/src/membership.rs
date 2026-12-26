//! Who is in the fleet, and who may change it.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use berth_api::{
    AcceptInvite, AppendChange, AuthorityInfo, ClaimFleet, Fleet, Invite, InviteState,
    InviteSummary, NewKey, NoPath, Problem, ProblemCode, RosterHead, RosterPage,
    ops::ROSTER_APPEND,
};
use berth_auth::{
    AclSpec, ObjectRef, PolicyKind, PolicyObject, PolicySpec, PublicKey, ScopePath, Signed,
    SignerId, Subject, Target, TargetKind, UserSpec,
};
use berth_fleet_core::{
    Assurance, ChainStore, Change, InviteAccept, InviteGrant, InviteKind, KeyEvidence, KeyGrant,
    KeyOwner, NodeRecord, Origin, Roster, RosterError, RosterOp, follow,
};
use berth_service::config::AdminKeys;
use berth_store::Expect;
use berth_types::{DeviceId, InviteId, Labels, Name, NodeId, UnixMillis};

use crate::{
    FleetNode,
    errors::{internal, roster_problem},
    records::InviteRecord,
    replica::{Also, Live, Next},
    sync::{head, is_outdated, page, report},
};

const HOME_REPLY: Duration = Duration::from_secs(10);
/// More addresses than this only make a node slower to reach.
const MAX_ADDRESSES: usize = 8;

/// A change that is not stored yet.
pub(crate) struct Draft {
    pub chain: ChainStore,
    pub also: Option<Also>,
}

/// The first administrator of a fleet.
#[derive(Clone)]
pub(crate) struct Owner {
    pub user: Name,
    pub authority: NewKey,
    pub devices: Vec<NewKey>,
}

impl From<ClaimFleet> for Owner {
    fn from(claim: ClaimFleet) -> Self {
        Self {
            user: claim.user,
            authority: claim.authority,
            devices: vec![claim.device],
        }
    }
}

impl Owner {
    /// The file does not say what holds the keys, so nothing better than a file is assumed.
    pub fn from_config(user: &Name, keys: &AdminKeys) -> Self {
        let key = |name: &Name, public_key: &PublicKey| NewKey {
            name: name.clone(),
            public_key: *public_key,
            assurance: Assurance::Software,
        };
        Self {
            user: user.clone(),
            authority: key(user, &keys.authority),
            devices: (keys.devices.iter())
                .map(|(name, device)| key(name, device))
                .collect(),
        }
    }

    fn is_in(&self, roster: &Roster) -> bool {
        let devices = self.devices.iter().all(|device| {
            let id = DeviceId::from_digest(&device.public_key.digest());
            (roster.policy().device(&id))
                .is_some_and(|(_, known)| known.spec.user == self.user && !known.revoked)
        });
        devices && (roster.authorities()).contains_key(&self.authority.public_key)
    }

    /// What makes the user an administrator.
    fn ops(&self, roster: &Roster) -> Result<Vec<RosterOp>, Problem> {
        let put = |name: Name, spec: PolicySpec| {
            PolicyObject::new(name, Labels::default(), None, &spec)
                .map(|object| RosterOp::PutPolicy(Box::new(object)))
                .map_err(|error| roster_problem(error.into()))
        };
        let mut ops = Vec::new();
        // Several users may have one authority in common.
        if !(roster.authorities()).contains_key(&self.authority.public_key) {
            ops.push(RosterOp::AddAuthority {
                key: self.authority.public_key,
                name: self.authority.name.clone(),
                assurance: self.authority.assurance,
            });
        }
        if !roster.policy().users.contains_key(&self.user) {
            ops.push(put(
                self.user.clone(),
                PolicySpec::User(UserSpec::default()),
            )?);
        }
        let admin = AclSpec {
            path: ScopePath::Root,
            subject: Subject::User(self.user.clone()),
            role: name("admin")?,
            propagate: true,
        };
        ops.push(put(
            name(&format!("{}-admin", self.user))?,
            PolicySpec::Acl(admin),
        )?);
        Ok(ops)
    }

    /// Adds the devices of the user, who is in the roster by now.
    fn keys(self, roster: &Roster) -> Result<Vec<RosterOp>, Problem> {
        let user = (roster.policy().unique(PolicyKind::User, &self.user))
            .ok_or_else(|| internal("the new user is not in the roster"))?;
        let mut ops = Vec::new();
        for device in self.devices {
            // The names of devices are those of the whole fleet, and every user may have a laptop.
            let is_taken = roster.policy().devices.contains_key(&device.name);
            let key = KeyGrant {
                name: if is_taken {
                    name(&format!("{}-{}", self.user, device.name))?
                } else {
                    device.name
                },
                key: device.public_key,
                owner: KeyOwner::Device { user: user.clone() },
                assurance: device.assurance,
                roles_ceiling: None,
                not_after: None,
            };
            let evidence = KeyEvidence::HomeAuthority;
            ops.push(RosterOp::AddKey { key, evidence });
        }
        Ok(ops)
    }
}

fn name(text: &str) -> Result<Name, Problem> {
    text.parse().map_err(|error| {
        let detail = format!("{text} is not a good name: {error}");
        Problem::new(ProblemCode::Unprocessable, detail)
    })
}

/// A device speaks for one user. The chain would give it to the last one that names it.
fn check_devices(owners: &[Owner]) -> Result<(), Problem> {
    let mut known = BTreeMap::new();
    for owner in owners {
        for device in &owner.devices {
            let one = format!("{} of {}", device.name, owner.user);
            if let Some(other) = known.insert(device.public_key, one.clone()) {
                let detail = format!("the devices {other} and {one} have the same key");
                return Err(Problem::new(ProblemCode::Unprocessable, detail));
            }
        }
    }
    Ok(())
}

impl FleetNode {
    /// Changes the chain as its home node. Nothing is stored if `change` fails.
    pub(crate) async fn at_home<T: Send + 'static>(
        self: &Arc<Self>,
        change: impl FnOnce(&Self, &Live, &mut Draft) -> Result<T, Problem> + Send + 'static,
    ) -> Result<T, Problem> {
        let this = self.clone();
        let next = move |live: &Live| {
            this.check_home(live)?;
            let mut draft = Draft {
                chain: live.chain.clone(),
                also: None,
            };
            this.record_removals(&mut draft.chain)?;
            let reply = change(&this, live, &mut draft)?;
            Ok(Next {
                chain: draft.chain,
                outdated: live.outdated,
                also: draft.also,
                reply,
            })
        };
        self.replica.change(next).await
    }

    pub(crate) fn is_claimed(&self, roster: &Roster) -> bool {
        let own_key = self.deps.node.signer.public();
        (roster.authorities().keys()).any(|key| *key != own_key)
    }

    pub(crate) fn describe(&self) -> Fleet {
        let roster = self.replica.roster();
        let (epoch, seq, head) = roster.head();
        Fleet {
            id: roster.fleet_id(),
            node: self.deps.node.id,
            home: roster.home(),
            claimed: self.is_claimed(&roster),
            authorities: (roster.authorities().iter())
                .map(|(key, authority)| AuthorityInfo {
                    name: authority.name.clone(),
                    key: *key,
                    assurance: authority.assurance,
                })
                .collect(),
            epoch,
            seq,
            head,
        }
    }

    /// Gives a new fleet its administrators and takes the node's own key away. All of it or
    /// nothing, so there is never a fleet that nobody can change.
    pub(crate) async fn claim_for(
        self: &Arc<Self>,
        owners: Vec<Owner>,
        origin: Origin,
    ) -> Result<(), Problem> {
        if self.is_claimed(&self.replica.roster()) {
            return self.check_owners(&owners);
        }
        check_devices(&owners)?;
        let (this, wanted) = (self.clone(), owners.clone());
        let claimed = self.at_home(move |node, live, draft| {
            if node.is_claimed(&live.roster) {
                return this.check_owners(&wanted);
            }
            for owner in wanted {
                for op in owner.ops(draft.chain.roster())? {
                    node.sign_change(&mut draft.chain, op, origin.clone())?;
                }
                for op in owner.keys(draft.chain.roster())? {
                    node.sign_change(&mut draft.chain, op, origin.clone())?;
                }
            }
            let own = RosterOp::RemoveAuthority {
                key: node.deps.node.signer.public(),
            };
            node.sign_change(&mut draft.chain, own, origin)
        });
        claimed.await
    }

    fn check_owners(&self, owners: &[Owner]) -> Result<(), Problem> {
        let roster = self.replica.roster();
        if owners.iter().all(|owner| owner.is_in(&roster)) {
            return Ok(());
        }
        let detail = "the fleet of this node has administrators already";
        Err(Problem::new(ProblemCode::Conflict, detail))
    }

    /// Takes in what an authority signed.
    pub(crate) async fn append_change(
        self: &Arc<Self>,
        change: AppendChange,
        from: Option<NodeId>,
    ) -> Result<RosterHead, Problem> {
        match change {
            AppendChange::Tombstone(tombstone) => {
                let this = self.clone();
                let next = move |live: &Live| {
                    let mut chain = live.chain.clone();
                    chain.bury(tombstone).map_err(roster_problem)?;
                    this.record_removals(&mut chain)?;
                    let reply = head(&chain);
                    Ok(Next {
                        chain,
                        outdated: live.outdated,
                        also: None,
                        reply,
                    })
                };
                self.replica.change(next).await
            }
            AppendChange::Change(change) => self.append_signed(change, from).await,
        }
    }

    async fn append_signed(
        self: &Arc<Self>,
        change: Signed<Change>,
        from: Option<NodeId>,
    ) -> Result<RosterHead, Problem> {
        let live = self.replica.now();
        let content = change.peek_unverified()?;
        if live.chain.has(content.seq, &change.digest()) {
            return Ok(head(&live.chain));
        }
        // Whoever changes the chain at another node than the home could make a fork. Moving the home
        // is the way out when there is no home node, and starts an epoch of its own.
        let moves_home = matches!(content.op, RosterOp::TransferHome { .. });
        if !moves_home && live.roster.home() != self.deps.node.id && !live.roster.home_is_gone() {
            // Two nodes that take each other for the home would pass it back and forth.
            if from.is_some() {
                self.check_home(&live)?;
            }
            return self.append_at_home(change).await;
        }
        self.check_author(&live.roster, &change, &content)?;
        let this = self.clone();
        let next = move |live: &Live| {
            let (mut chain, mut outdated) = (live.chain.clone(), live.outdated);
            if moves_home {
                let digest = change.digest();
                let followed = follow(&chain, &[change]).map_err(roster_problem)?;
                outdated = is_outdated(live, &followed);
                report(&followed, followed.chain.roster());
                chain = followed.chain;
                if let Some(error) = followed.stopped {
                    return Err(roster_problem(error));
                }
                if !chain.has(content.seq, &digest) {
                    let detail = "the home was moved to another node at the same time";
                    return Err(Problem::new(ProblemCode::Conflict, detail));
                }
            } else {
                this.check_home(live)?;
                // Whoever tells every node of it makes the others pass it on at the same time.
                if !chain.has(content.seq, &change.digest()) {
                    chain.append(change).map_err(roster_problem)?;
                }
            }
            this.record_removals(&mut chain)?;
            let reply = head(&chain);
            Ok(Next {
                chain,
                outdated,
                also: None,
                reply,
            })
        };
        self.replica.change(next).await
    }

    /// Anybody may send a change. Following one means to verify the whole chain again while others
    /// wait, so that is only for what an authority signed.
    fn check_author(
        &self,
        roster: &Roster,
        change: &Signed<Change>,
        content: &Change,
    ) -> Result<(), Problem> {
        let author = change.claimed_key();
        if !roster.authorities().contains_key(author) {
            return Err(roster_problem(RosterError::NotAllowed));
        }
        change.verify(author)?;
        let now = self.deps.clock.now();
        if roster.is_postdated(content.at, now) {
            let ahead = content.at.0.saturating_sub(now.0) / 1000;
            let detail = format!(
                "the change is dated {ahead} seconds after the time on {}",
                self.deps.node.name
            );
            return Err(Problem::new(ProblemCode::Unprocessable, detail)
                .with_hint("set the clock of the device that signed it, or that of the node"));
        }
        Ok(())
    }

    async fn append_at_home(
        self: &Arc<Self>,
        change: Signed<Change>,
    ) -> Result<RosterHead, Problem> {
        let home = self.peers.node(&self.replica.roster().home())?;
        let change = AppendChange::Change(change);
        let reply = (self.peers).call(&home, &ROSTER_APPEND, &NoPath {}, &change, HOME_REPLY);
        let head =
            (reply.await).map_err(|error| error.into_problem(ProblemCode::HomeUnreachable))?;
        self.peers.learn_head(home.id, head);
        if let Err(error) = self.sync_with(&home).await {
            tracing::debug!(%error, "cannot fetch the change that the home node took");
        }
        Ok(head)
    }

    pub(crate) async fn announce(
        &self,
        invite: Signed<InviteGrant>,
        target: &Target,
    ) -> Result<Invite, Problem> {
        let live = self.replica.now();
        self.check_home(&live)?;
        let now = self.deps.clock.now();
        let grant = (live.roster.open_invite(&invite, now)).map_err(roster_problem)?;
        if target.kind == TargetKind::Key && !matches!(grant.kind, InviteKind::Device { .. }) {
            let detail = "only somebody who manages the fleet can invite a node";
            return Err(Problem::new(ProblemCode::Forbidden, detail));
        }
        let record = InviteRecord {
            id: grant.id,
            invite,
        };
        (self.deps.store)
            .write(move |tx| tx.put(&record, Expect::Any).map(drop))
            .await?;
        Ok(describe_invite(&live.roster, &grant, now))
    }

    pub(crate) async fn list_invites(&self) -> Result<Vec<Invite>, Problem> {
        let live = self.replica.now();
        self.check_home(&live)?;
        let now = self.deps.clock.now();
        let rows = self.deps.store.read(|tx| tx.list::<InviteRecord>()).await?;
        let invites = rows.iter().filter_map(|row| {
            // The invite was verified before it was stored, and its author may be gone since.
            let grant = row.record.invite.peek_unverified().ok()?;
            let is_ours = grant.fleet == live.roster.fleet_id();
            is_ours.then(|| describe_invite(&live.roster, &grant, now))
        });
        Ok(invites.collect())
    }

    /// An invite that was never announced can be revoked too, by whoever may change the fleet.
    pub(crate) async fn find_invite(&self, id: InviteId) -> Result<Target, Problem> {
        let key = id.to_string();
        let row = self.deps.store.read(move |tx| tx.get::<InviteRecord>(&key));
        let invite = row.await?.map(|row| row.record.invite.peek_unverified());
        let object = ObjectRef::Invite(id);
        Ok(match invite.transpose()? {
            Some(InviteGrant {
                kind: InviteKind::Device { .. },
                ..
            }) => Target::key(object),
            _ => Target {
                object: Some(object),
                ..Target::fleet()
            },
        })
    }

    pub(crate) async fn revoke(
        self: &Arc<Self>,
        id: InviteId,
        origin: Origin,
    ) -> Result<(), Problem> {
        let revoked = self.at_home(move |node, live, draft| {
            if live.roster.invite_is_spent(&id) && live.roster.joined_with(&id).is_none() {
                return Ok(());
            }
            node.sign_change(&mut draft.chain, RosterOp::RevokeInvite { id }, origin)
        });
        revoked.await.map_err(|problem| match problem.code {
            ProblemCode::Forbidden => Problem::new(ProblemCode::Conflict, problem.detail)
                .with_hint("remove the node or device that joined with it"),
            _ => problem,
        })
    }

    /// Lets in whoever holds the one-time key of an invite.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        request: AcceptInvite,
    ) -> Result<RosterPage, Problem> {
        let AcceptInvite {
            invite,
            accept,
            addrs,
        } = request;
        let admitted = self.at_home(move |node, live, draft| {
            let now = node.deps.clock.now();
            let usable = live.roster.usable_invite(&invite, now);
            let (grant, joined) = usable.map_err(roster_problem)?;
            let accepted = accept.verify(&grant.key)?.into_inner();
            if let Some(joined) = joined {
                return if joined == joiner(&grant.kind, &accepted) {
                    Ok(everything(&live.chain))
                } else {
                    Err(roster_problem(RosterError::InviteSpent))
                };
            }
            let option = match grant.kind {
                InviteKind::Node { .. } => "--name",
                InviteKind::Device { .. } => "--device",
            };
            let evidence = KeyEvidence::Invite { invite, accept };
            let op = welcome(grant.kind, accepted, evidence, addrs, now)?;
            let added = node.sign_change(&mut draft.chain, op, Origin::Authority);
            added.map_err(|problem| match problem.code {
                ProblemCode::AlreadyExists => problem.with_hint(format!(
                    "use the same invite with `{option}` and another name"
                )),
                _ => problem,
            })?;
            Ok(everything(&draft.chain))
        });
        admitted.await
    }
}

pub(crate) fn everything(chain: &ChainStore) -> RosterPage {
    page(chain, chain.changes().to_vec())
}

fn joiner(kind: &InviteKind, accept: &InviteAccept) -> SignerId {
    let digest = accept.sign_key.digest();
    match kind {
        InviteKind::Node { .. } => SignerId::Node(NodeId::from_digest(&digest)),
        InviteKind::Device { .. } => SignerId::Device(DeviceId::from_digest(&digest)),
    }
}

/// The change that adds whoever was invited.
fn welcome(
    kind: InviteKind,
    accept: InviteAccept,
    evidence: KeyEvidence,
    addrs: Vec<SocketAddr>,
    now: UnixMillis,
) -> Result<RosterOp, Problem> {
    match kind {
        InviteKind::Node {
            labels,
            pools,
            explicit_only,
        } => {
            let (Some(transport_key), Some(arch)) = (accept.transport_key, accept.arch) else {
                let detail = "a node has to name its transport key and its architecture";
                return Err(Problem::new(ProblemCode::Unprocessable, detail));
            };
            let addrs: BTreeSet<_> = (addrs.into_iter())
                .filter(|addr| !addr.ip().is_unspecified() && addr.port() != 0)
                .collect();
            let record = NodeRecord {
                id: NodeId::from_digest(&accept.sign_key.digest()),
                name: accept.name,
                sign_key: accept.sign_key,
                transport_key,
                arch,
                labels,
                pools,
                explicit_only,
                addrs: addrs.into_iter().take(MAX_ADDRESSES).collect(),
                joined: now,
            };
            Ok(RosterOp::AddNode { record, evidence })
        }
        InviteKind::Device {
            user,
            roles_ceiling,
        } => {
            let key = KeyGrant {
                name: accept.name,
                key: accept.sign_key,
                owner: KeyOwner::Device { user },
                // The new device cannot prove here where it keeps its key.
                assurance: Assurance::Software,
                roles_ceiling,
                not_after: None,
            };
            Ok(RosterOp::AddKey { key, evidence })
        }
    }
}

fn describe_invite(roster: &Roster, grant: &InviteGrant, now: UnixMillis) -> Invite {
    let state = if roster.joined_with(&grant.id).is_some() {
        InviteState::Used
    } else if roster.invite_is_spent(&grant.id) {
        InviteState::Revoked
    } else if grant.not_after <= now {
        InviteState::Expired
    } else if roster.invite_is_void(grant) {
        InviteState::Void
    } else {
        InviteState::Open
    };
    let kind = match grant.kind.clone() {
        InviteKind::Node {
            labels,
            pools,
            explicit_only,
        } => InviteSummary::Node {
            labels,
            pools,
            explicit_only,
        },
        InviteKind::Device {
            user,
            roles_ceiling,
        } => InviteSummary::Device {
            user: user.name,
            roles_ceiling: roles_ceiling.map(|role| role.name),
        },
    };
    Invite {
        id: grant.id,
        kind,
        not_after: grant.not_after,
        state,
    }
}

/// Who asked, for whoever reads the chain later.
pub(crate) fn origin(
    node: NodeId,
    permit: &berth_auth::Permit,
    proof: Option<&Signed<berth_auth::RequestProof>>,
) -> Result<Origin, Problem> {
    if let Some(proof) = proof {
        return Ok(Origin::Request(proof.to_token().into_bytes()));
    }
    let principal = permit
        .principal()
        .ok_or_else(|| internal("nobody asks for this change"))?;
    Origin::local(node, principal).map_err(|error| internal(error.to_string()))
}
