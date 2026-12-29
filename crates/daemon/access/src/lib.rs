//! The fleet's policy as API objects, the local accounts that may use it, and the audit log. Every
//! change of the policy goes through the roster.

mod accounts;
mod audit;
mod backup_keys;
mod grants;
mod policy;
mod projects;

use std::sync::Arc;

use async_trait::async_trait;
use roost_api::{
    Applied, AskProject, AuditQuery, AuditRecord, BackupKey, BackupKeySpec, Problem, ProblemCode,
    ProjectContents, PutRequest, RevokeQuery, RevokedKey, ops,
};
use roost_auth::{
    KeyDirectory, KeyRecord, ObjectRef, Permit, Policy, PolicyKind, PolicySpec, Principal, Signed,
    SignerId, Target,
};
use roost_fleet_core::{KeyBinding, Roster};
use roost_service::{AccessService, Deps, NamedPolicy, UnixPeer, WriteOptions};
use roost_types::{FleetId, Labels, Name, NodeId};
use tokio::sync::Mutex;

use accounts::Accounts;
use audit::AuditLog;
use projects::{Holdings, Services};

struct Access {
    deps: Deps,
    accounts: Accounts,
    log: AuditLog,
    holdings: Box<dyn Holdings>,
    /// What a change may do depends on the policy, so nobody may change that in between.
    changing: Mutex<()>,
    /// Held while the other nodes are asked about a project that is to be deleted.
    clearing: Mutex<()>,
}

pub fn new(deps: Deps) -> Arc<dyn AccessService> {
    let accounts = Accounts::of_host(&deps);
    let holdings = Box::new(Services(deps.clone()));
    Arc::new(Access::new(deps, accounts, holdings))
}

/// Tests cannot be the accounts that a node in system mode knows.
#[cfg(feature = "testing")]
pub fn with_converger(deps: Deps, uid: u32) -> Arc<dyn AccessService> {
    let accounts = Accounts::new(0, &deps.config.local_admins.clone(), Some(uid));
    let holdings = Box::new(Services(deps.clone()));
    Arc::new(Access::new(deps, accounts, holdings))
}

/// Until there is a roster, nobody has a key.
struct NoKeys(NodeId);

impl KeyDirectory for NoKeys {
    fn fleet(&self) -> FleetId {
        FleetId::new([0; 16])
    }

    fn home(&self) -> NodeId {
        self.0
    }

    fn key(&self, _id: &SignerId) -> Option<KeyRecord> {
        None
    }

    fn local_user(&self, _node: &NodeId, _uid: u32) -> Option<Name> {
        None
    }
}

impl Access {
    fn new(deps: Deps, accounts: Accounts, holdings: Box<dyn Holdings>) -> Self {
        let log = AuditLog::new(deps.store.clone(), deps.clock.clone());
        Self {
            deps,
            accounts,
            log,
            holdings,
            changing: Mutex::default(),
            clearing: Mutex::default(),
        }
    }

    fn roster(&self) -> Result<Arc<Roster>, Problem> {
        Ok(self.deps.late.fleet()?.roster())
    }
}

#[async_trait]
impl AccessService for Access {
    fn policy(&self) -> Arc<Policy> {
        let roster = self.roster();
        Arc::new(roster.map_or_else(|_| Policy::default(), |roster| roster.policy().clone()))
    }

    fn directory(&self) -> Arc<dyn KeyDirectory> {
        match self.roster() {
            Ok(roster) => roster,
            Err(_) => Arc::new(NoKeys(self.deps.node.id)),
        }
    }

    async fn local_principal(&self, peer: UnixPeer) -> Result<Principal, Problem> {
        let node = self.deps.node.id;
        self.accounts.principal(node, peer.uid, &*self.directory())
    }

    async fn target(&self, kind: PolicyKind, name: &Name) -> Result<Target, Problem> {
        let roster = self.roster()?;
        let known = policy::object(roster.policy(), kind, name);
        let object = ObjectRef::Policy {
            kind,
            name: name.clone(),
        };
        let mut target = match kind {
            PolicyKind::Project => Target::project(name.clone()),
            PolicyKind::Token | PolicyKind::Device => Target::key(object),
            PolicyKind::Grant => {
                let grant = roster.policy().grants.get(name);
                let grant = grant.ok_or_else(|| policy::unknown(kind, name))?;
                Target::grant(name.clone(), grant.entry.spec.project.clone())
            }
            PolicyKind::Settings => Target::fleet_settings(),
            PolicyKind::User | PolicyKind::Group | PolicyKind::Role | PolicyKind::Acl => {
                Target::access(Some(object))
            }
        };
        target.managed_by = known.and_then(|known| known.entry.managed_by);
        Ok(target)
    }

    async fn key_target(&self, key: SignerId) -> Result<Target, Problem> {
        Ok(Target::key(ObjectRef::Key(key)))
    }

    async fn list(
        &self,
        _principal: &Principal,
        kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem> {
        Ok(policy::objects(self.roster()?.policy(), kind))
    }

    async fn get(&self, permit: &Permit) -> Result<NamedPolicy, Problem> {
        self.read(permit)
    }

    async fn put(
        &self,
        permit: &Permit,
        labels: Labels,
        spec: PolicySpec,
        binding: Option<Signed<KeyBinding>>,
        options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        let options = options.permitted_by(permit);
        self.write(permit, labels, spec, binding, options).await
    }

    async fn delete(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        self.remove(permit, options.permitted_by(permit)).await
    }

    async fn revoke_key(
        &self,
        permit: &Permit,
        query: RevokeQuery,
    ) -> Result<Applied<RevokedKey>, Problem> {
        self.revoke(permit, query).await
    }

    async fn backup_keys(&self, _principal: &Principal) -> Result<Vec<BackupKey>, Problem> {
        self.all_backup_keys()
    }

    async fn put_backup_key(
        &self,
        permit: &Permit,
        name: Name,
        key: PutRequest<BackupKeySpec>,
        options: WriteOptions,
    ) -> Result<Applied<BackupKey>, Problem> {
        let options = options.permitted_by(permit);
        self.write_backup_key(permit, name, key, options).await
    }

    async fn delete_backup_key(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        let options = options.permitted_by(permit);
        self.remove_backup_key(permit, name, options).await
    }

    async fn answer_project(
        &self,
        permit: &Permit,
        ask: AskProject,
    ) -> Result<ProjectContents, Problem> {
        self.answer(permit, ask).await
    }

    async fn audit(&self, record: AuditRecord) -> Result<(), Problem> {
        self.log.add(record).await
    }

    async fn flush_audit(&self) -> Result<(), Problem> {
        self.log.flush().await
    }

    async fn audit_list(
        &self,
        permit: &Permit,
        query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem> {
        permit.require(ops::AUDIT_LIST.spec.id)?;
        self.log.list(&query).await
    }
}

fn internal(error: impl std::fmt::Display) -> Problem {
    Problem::new(ProblemCode::Internal, error.to_string())
}

fn invalid(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemCode::Unprocessable, detail)
}

#[cfg(test)]
mod testing;
