use std::sync::Arc;

use async_trait::async_trait;
use roost_api::{
    Applied, AskProject, AuditQuery, AuditRecord, BackupKey, BackupKeySpec, OpSpec, Problem,
    ProjectContents, PutRequest, RevokeQuery, RevokedKey, collection, ops,
};
use roost_auth::{
    GrantResolved, KeyDirectory, Permit, Policy, PolicyEntry, PolicyKind, PolicySpec, Principal,
    Signed, SignerId, Target,
};
use roost_fleet_core::KeyBinding;
use roost_types::{Labels, Name};

use crate::WriteOptions;

/// Credentials the kernel reports for a peer on the local socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnixPeer {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedPolicy {
    pub name: Name,
    pub entry: PolicyEntry<PolicySpec>,
    /// Only for a grant: what its names meant when it was written.
    pub resolved: Option<GrantResolved>,
    /// Whether the spec has parts that only a newer version knows.
    pub partial: bool,
}

impl NamedPolicy {
    /// Changes with every write, also when an object of the same name was deleted in between.
    pub fn version(&self) -> String {
        format!("{}-{}", self.entry.generation.0, self.entry.updated_at.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyVerb {
    List,
    Get,
    Put,
    Delete,
}

/// The operation that does something to objects of a kind. `None` for the settings of the fleet, which
/// are one object that always exists, and a verb that lists or deletes.
pub fn policy_op(kind: PolicyKind, verb: PolicyVerb) -> Option<&'static OpSpec> {
    if kind == PolicyKind::Settings {
        return match verb {
            PolicyVerb::Get => Some(ops::FLEET_SETTINGS_GET.spec),
            PolicyVerb::Put => Some(ops::FLEET_SETTINGS_PUT.spec),
            PolicyVerb::List | PolicyVerb::Delete => None,
        };
    }
    let collection = collection(kind.into())?;
    Some(match verb {
        PolicyVerb::List => collection.list,
        PolicyVerb::Get => collection.get,
        PolicyVerb::Put => collection.put,
        PolicyVerb::Delete => collection.delete,
    })
}

/// Projects, users, groups, roles, ACL entries, tokens, devices and grants, and the audit log.
#[cfg_attr(feature = "testing", roost_test_double::double(TestAccess))]
#[async_trait]
pub trait AccessService: Send + Sync {
    fn policy(&self) -> Arc<Policy>;
    fn directory(&self) -> Arc<dyn KeyDirectory>;
    /// Refuses a user that nothing maps to a principal.
    async fn local_principal(&self, peer: UnixPeer) -> Result<Principal, Problem>;

    /// The object need not exist.
    async fn target(&self, kind: PolicyKind, name: &Name) -> Result<Target, Problem>;
    async fn key_target(&self, key: SignerId) -> Result<Target, Problem>;
    /// Every object of the kind. The caller authorizes each item.
    async fn list(
        &self,
        principal: &Principal,
        kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem>;
    async fn get(&self, permit: &Permit) -> Result<NamedPolicy, Problem>;
    /// `binding` approves the key of a new device or token. What the names in a grant mean is worked
    /// out here, whatever the resolved part of `spec` says.
    async fn put(
        &self,
        permit: &Permit,
        labels: Labels,
        spec: PolicySpec,
        binding: Option<Signed<KeyBinding>>,
        options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem>;
    /// Revokes a token or a device, like [`Self::revoke_key`]: the roster never forgets a key. A
    /// project goes only once every node said that it has nothing in it.
    async fn delete(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem>;
    async fn revoke_key(
        &self,
        permit: &Permit,
        query: RevokeQuery,
    ) -> Result<Applied<RevokedKey>, Problem>;

    /// The public half of every key that opens backups. Whoever may read the fleet may see them.
    async fn backup_keys(&self, principal: &Principal) -> Result<Vec<BackupKey>, Problem>;
    async fn put_backup_key(
        &self,
        permit: &Permit,
        name: Name,
        key: PutRequest<BackupKeySpec>,
        options: WriteOptions,
    ) -> Result<Applied<BackupKey>, Problem>;
    /// The key still opens what was encrypted for it.
    async fn delete_backup_key(
        &self,
        permit: &Permit,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem>;

    /// Answers the home node that wants to delete a project.
    async fn answer_project(
        &self,
        permit: &Permit,
        _ask: AskProject,
    ) -> Result<ProjectContents, Problem> {
        permit.require(ops::NODERPC_PROJECT.spec.id)?;
        Err(Problem::not_implemented("looking into a project"))
    }

    /// Must succeed before a mutation has any effect.
    async fn audit(&self, record: AuditRecord) -> Result<(), Problem>;
    /// Stores what is only counted so far, for the end of the process. Whoever keeps nothing back
    /// has nothing to store.
    async fn flush_audit(&self) -> Result<(), Problem> {
        Ok(())
    }
    async fn audit_list(
        &self,
        permit: &Permit,
        query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_policy_has_every_verb() {
        let id = |kind, verb| policy_op(kind, verb).map(|op| op.id);
        for kind in PolicyKind::ALL.iter().copied() {
            let expected = |verb| match (kind, verb) {
                (PolicyKind::Settings, "list" | "delete") => None,
                (PolicyKind::Settings, verb) => Some(format!("fleet.settings.{verb}")),
                (kind, verb) => Some(format!("{kind}.{verb}")),
            };
            for (verb, called) in [
                (PolicyVerb::List, "list"),
                (PolicyVerb::Get, "get"),
                (PolicyVerb::Put, "put"),
                (PolicyVerb::Delete, "delete"),
            ] {
                assert_eq!(
                    id(kind, verb),
                    expected(called).as_deref(),
                    "{kind} {verb:?}"
                );
            }
        }
    }
}
