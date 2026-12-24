//! The fleet's policy as API objects. Every change goes through the roster.

use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{Applied, AuditQuery, AuditRecord, Problem, ProblemCode, RevokedKey};
use berth_auth::{
    KeyDirectory, ObjectRef, Permit, Policy, PolicyKind, PolicySpec, Principal, Signed, SignerId,
    Target, UserVia,
};
use berth_fleet_core::{KeyBinding, Roster};
use berth_privd_proto::HostMode;
use berth_service::{AccessService, Deps, NamedPolicy, UnixPeer, WriteOptions};
use berth_types::{Labels, Name, UnixMillis};

struct Access {
    deps: Deps,
}

pub fn new(deps: Deps) -> Arc<dyn AccessService> {
    Arc::new(Access { deps })
}

/// Records read at once to answer one query.
const AUDIT_PAGE: u32 = 1000;

impl Access {
    fn roster(&self) -> Arc<Roster> {
        match self.deps.late.fleet() {
            Ok(fleet) => fleet.roster(),
            Err(_) => unreachable!("berthd accepts callers only after every service is wired"),
        }
    }

    fn is_local_admin(&self, uid: u32) -> bool {
        let runs_berth = match self.deps.host.mode() {
            HostMode::User => rustix::process::geteuid().as_raw(),
            HostMode::System => 0,
        };
        uid == runs_berth || self.deps.config.local_admins.contains(&uid)
    }
}

#[async_trait]
impl AccessService for Access {
    fn policy(&self) -> Arc<Policy> {
        Arc::new(self.roster().policy().clone())
    }

    fn directory(&self) -> Arc<dyn KeyDirectory> {
        self.roster()
    }

    async fn local_principal(&self, peer: UnixPeer) -> Result<Principal, Problem> {
        let (node, uid) = (self.deps.node.id, peer.uid);
        if self.is_local_admin(uid) {
            return Ok(Principal::LocalAdmin {
                node,
                uid,
                manifest: None,
            });
        }
        let user = self.directory().local_user(&node, uid).ok_or_else(|| {
            let detail = format!("the Unix user {uid} may not use berth on this node");
            Problem::new(ProblemCode::Forbidden, detail)
        })?;
        Ok(Principal::User {
            user,
            via: UserVia::LocalSocket { node, uid },
        })
    }

    async fn target(&self, kind: PolicyKind, name: &Name) -> Result<Target, Problem> {
        let object = ObjectRef::Policy {
            kind,
            name: name.clone(),
        };
        Ok(match kind {
            PolicyKind::Project => Target::project(name.clone()),
            PolicyKind::Token | PolicyKind::Device => Target::key(object),
            PolicyKind::Grant => {
                let roster = self.roster();
                let grant = roster.policy().grants.get(name).ok_or_else(|| {
                    Problem::new(ProblemCode::NotFound, format!("there is no grant {name}"))
                })?;
                Target::grant(name.clone(), grant.entry.spec.project.clone())
            }
            PolicyKind::User | PolicyKind::Group | PolicyKind::Role | PolicyKind::Acl => {
                Target::access(Some(object))
            }
        })
    }

    async fn key_target(&self, key: SignerId) -> Result<Target, Problem> {
        Ok(Target::key(ObjectRef::Key(key)))
    }

    async fn list(
        &self,
        _principal: &Principal,
        _kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem> {
        Err(Problem::not_implemented("access.list"))
    }

    async fn get(&self, _permit: &Permit) -> Result<NamedPolicy, Problem> {
        Err(Problem::not_implemented("access.get"))
    }

    async fn put(
        &self,
        _permit: &Permit,
        _labels: Labels,
        _spec: PolicySpec,
        _binding: Option<Signed<KeyBinding>>,
        _options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        Err(Problem::not_implemented("access.put"))
    }

    async fn delete(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        Err(Problem::not_implemented("access.delete"))
    }

    async fn revoke_key(
        &self,
        permit: &Permit,
        _dry_run: bool,
    ) -> Result<Applied<RevokedKey>, Problem> {
        permit.require("key.revoke")?;
        Err(Problem::not_implemented("access.revoke_key"))
    }

    async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        let store = &self.deps.store;
        store.write(move |tx| tx.append_audit(&record)).await?;
        Ok(())
    }

    async fn audit_list(
        &self,
        permit: &Permit,
        query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem> {
        permit.require("audit.list")?;
        if query.denied {
            return Err(Problem::not_implemented("listing only what was denied"));
        }
        let since = query.since.unwrap_or(UnixMillis(0));
        let limit = query.limit.unwrap_or(AUDIT_PAGE).min(AUDIT_PAGE);
        let store = &self.deps.store;
        Ok(store.read(move |tx| tx.audit_since(since, limit)).await?)
    }
}
