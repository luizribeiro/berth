//! What this service asks the others.

use async_trait::async_trait;
use berth_api::{Problem, Vm};
use berth_auth::{Principal, Target};
use berth_service::Deps;
use berth_types::Name;

#[async_trait]
pub trait World: Send + Sync {
    /// Every VM of this node.
    async fn vms(&self) -> Result<Vec<Vm>, Problem>;
    fn pool_target(&self, pool: Name) -> Result<Target, Problem>;
}

/// The services of this berthd.
pub struct Services(pub Deps);

#[async_trait]
impl World for Services {
    async fn vms(&self) -> Result<Vec<Vm>, Problem> {
        // Lists are complete, whoever asks.
        let asking = Principal::Node {
            node: self.0.node.id,
        };
        self.0.late.vms()?.list(&asking).await
    }

    fn pool_target(&self, pool: Name) -> Result<Target, Problem> {
        let nodes = self.0.late.fleet()?.node_facts();
        Ok(Target::storage(pool, self.0.node.id, &nodes))
    }
}
