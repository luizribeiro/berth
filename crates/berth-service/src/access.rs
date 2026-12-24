use std::sync::Arc;

use async_trait::async_trait;
use berth_api::{Applied, AuditQuery, AuditRecord, Problem};
use berth_auth::{
    KeyDirectory, Permit, Policy, PolicyEntry, PolicyKind, PolicyObject, PolicySpec, Principal,
    Target,
};
use berth_types::Name;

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
}

/// Projects, users, groups, roles, ACL entries, tokens, devices and grants, and the audit log.
#[async_trait]
pub trait AccessService: Send + Sync {
    fn policy(&self) -> Arc<Policy>;
    fn directory(&self) -> Arc<dyn KeyDirectory>;
    /// Refuses a user that nothing maps to a principal.
    async fn local_principal(&self, peer: UnixPeer) -> Result<Principal, Problem>;

    async fn target(&self, kind: PolicyKind, name: &Name) -> Result<Target, Problem>;
    /// Every object of the kind. The caller authorizes each item.
    async fn list(
        &self,
        principal: &Principal,
        kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem>;
    async fn get(
        &self,
        permit: &Permit,
        kind: PolicyKind,
        name: &Name,
    ) -> Result<NamedPolicy, Problem>;
    async fn put(
        &self,
        permit: &Permit,
        object: PolicyObject,
        options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem>;
    async fn delete(
        &self,
        permit: &Permit,
        kind: PolicyKind,
        name: &Name,
        options: WriteOptions,
    ) -> Result<(), Problem>;

    /// Must succeed before a mutation has any effect.
    async fn audit(&self, record: AuditRecord) -> Result<(), Problem>;
    async fn audit_list(
        &self,
        permit: &Permit,
        query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem>;
}
