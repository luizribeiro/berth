//! The fleet's policy as API objects. Every change goes through the roster.
#![allow(clippy::todo)]

use async_trait::async_trait;
use berth_api::{Applied, AuditQuery, AuditRecord, Problem};
use berth_auth::{KeyDirectory, Permit, Policy, PolicyKind, PolicyObject, Principal, Target};
use berth_service::{AccessService, Deps, NamedPolicy, UnixPeer, WriteOptions};
use berth_types::Name;
use std::sync::Arc;

struct Access {
    _deps: Deps,
}

pub fn new(deps: Deps) -> Arc<dyn AccessService> {
    Arc::new(Access { _deps: deps })
}

#[async_trait]
impl AccessService for Access {
    fn policy(&self) -> Arc<Policy> {
        todo!()
    }

    fn directory(&self) -> Arc<dyn KeyDirectory> {
        todo!()
    }

    async fn local_principal(&self, _peer: UnixPeer) -> Result<Principal, Problem> {
        Err(Problem::not_implemented("access.local_principal"))
    }

    async fn target(&self, _kind: PolicyKind, _name: &Name) -> Result<Target, Problem> {
        Err(Problem::not_implemented("access.target"))
    }

    async fn list(
        &self,
        _principal: &Principal,
        _kind: PolicyKind,
    ) -> Result<Vec<NamedPolicy>, Problem> {
        Err(Problem::not_implemented("access.list"))
    }

    async fn get(
        &self,
        _permit: &Permit,
        _kind: PolicyKind,
        _name: &Name,
    ) -> Result<NamedPolicy, Problem> {
        Err(Problem::not_implemented("access.get"))
    }

    async fn put(
        &self,
        _permit: &Permit,
        _object: PolicyObject,
        _options: WriteOptions,
    ) -> Result<Applied<NamedPolicy>, Problem> {
        Err(Problem::not_implemented("access.put"))
    }

    async fn delete(
        &self,
        _permit: &Permit,
        _kind: PolicyKind,
        _name: &Name,
        _options: WriteOptions,
    ) -> Result<(), Problem> {
        Err(Problem::not_implemented("access.delete"))
    }

    async fn audit(&self, _record: AuditRecord) -> Result<(), Problem> {
        Err(Problem::not_implemented("access.audit"))
    }

    async fn audit_list(
        &self,
        _permit: &Permit,
        _query: AuditQuery,
    ) -> Result<Vec<AuditRecord>, Problem> {
        Err(Problem::not_implemented("access.audit_list"))
    }
}
