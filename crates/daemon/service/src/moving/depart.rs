use async_trait::async_trait;
use roost_api::Problem;
use roost_auth::{Permit, Signed};
use roost_fleet_core::VmRecord;
use roost_store::{Record, StoreError, Tx};
use roost_types::{Blake3, NodeId, OperationId, VmId, VolumeId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Move, Ready};
use crate::transfer::Volumes;

/// The locked source remembers its own digest before asking the destination for a
/// receipt. On a lost reply it must never adopt a digest supplied by its peer.
#[derive(Serialize, Deserialize)]
pub struct Departure {
    pub operation: OperationId,
    pub content: Option<Blake3>,
    pub volumes: Vec<VolumeId>,
}

impl Record for Departure {
    const KIND: &'static str = "vm_departure";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.operation.to_string()
    }
}

pub fn releases(tx: &Tx<'_>) -> Result<Vec<(VmId, OperationId)>, StoreError> {
    Ok(tx
        .list::<super::Release>()?
        .into_iter()
        .map(|row| (row.record.vm, row.record.operation))
        .collect())
}

pub struct Outgoing {
    pub plan: Move,
    pub definition: Option<Value>,
    pub volumes: Volumes,
    pub blockers: Vec<String>,
}

#[async_trait]
pub trait Source: Send + Sync {
    async fn inspect(
        &self,
        permit: &Permit,
        to: NodeId,
        seen: &str,
        switch_backend: Option<roost_api::SwitchBackend>,
    ) -> Result<Outgoing, Problem>;
    async fn block(&self, plan: Move, seen: &str) -> Result<(), Problem>;
    async fn copied(&self, operation: OperationId, content: Blake3) -> Result<(), Problem>;
    async fn surrender(&self, plan: Move, ready: Signed<Ready>) -> Result<(), Problem>;
    async fn cancel(&self, vm: VmId, operation: OperationId) -> Result<Move, Problem>;
    async fn release(&self, vm: VmId, operation: OperationId) -> Result<(), Problem>;
    async fn retire(&self, plan: Move) -> Result<(), Problem>;
    async fn delivered(
        &self,
        operation: OperationId,
        receipt: Option<Signed<VmRecord>>,
    ) -> Result<(), Problem>;
    async fn expire(&self, operation: OperationId) -> Result<(), Problem>;
}
