use async_trait::async_trait;
use roost_api::Problem;
use roost_auth::Signed;
use roost_fleet_core::{HandOver, VmRecord};
use roost_spec::CompleteSpec;
use roost_types::{Blake3, OperationId};
use serde_json::Value;

use super::{Cancellation, Move, Ready};
use crate::transfer::Volumes;

/// The receiving node owns these volumes. Once verified nobody may overwrite them.
pub struct Stage {
    pub volumes: Volumes,
    pub ready: Option<Signed<Ready>>,
}

/// The caller authorizes the move and serializes transfer, verification and cancellation.
#[async_trait]
pub trait Destination: Send + Sync {
    fn spec(&self, definition: &Value) -> Result<CompleteSpec, Problem>;
    async fn check(&self, plan: Move, definition: Value) -> Result<Vec<Problem>, Problem>;
    async fn reserve(&self, plan: Move, definition: Value) -> Result<Stage, Problem>;
    async fn verified(
        &self,
        operation: OperationId,
        content: Blake3,
    ) -> Result<Signed<Ready>, Problem>;
    async fn activate(
        &self,
        operation: OperationId,
        step: Signed<HandOver>,
    ) -> Result<Signed<VmRecord>, Problem>;
    async fn discard(&self, plan: Move, cancelled: Signed<Cancellation>) -> Result<(), Problem>;
}
