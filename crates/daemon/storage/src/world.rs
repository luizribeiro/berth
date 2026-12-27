//! What this service asks the others.

use std::sync::Arc;

use async_trait::async_trait;
use roost_api::{ImageSettings, Problem, Vm};
use roost_auth::{Policy, Principal, Privilege, PrivilegeSet, Target, effective_on};
use roost_service::{Deps, Growth, ImageContent, projects::hear_of_project};
use roost_types::{Name, NodeId, Sha256};

#[async_trait]
pub trait World: Send + Sync {
    /// Every VM of this node.
    async fn vms(&self) -> Result<Vec<Vm>, Problem>;
    /// Fails if the node cannot read one of its VMs, because that one may use anything.
    async fn all_vms(&self) -> Result<Vec<Vm>, Problem>;
    /// Lets the VM that uses a volume have it in its new size.
    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem>;
    fn privileges(&self, who: &Principal, target: &Target) -> Result<PrivilegeSet, Problem>;
    fn pool_target(&self, pool: Name) -> Result<Target, Problem>;
    fn policy(&self) -> Result<Arc<Policy>, Problem>;
    /// What the node says about its images.
    fn settings(&self) -> Result<ImageSettings, Problem>;
    /// The policy with what the home node says about a project that was about to be deleted.
    async fn policy_about(&self, project: &Name) -> Result<Arc<Policy>, Problem>;
    /// An image of another node. Nobody has checked its digest yet.
    async fn peer_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem>;
}

/// The services of this roostd.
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

    async fn all_vms(&self) -> Result<Vec<Vm>, Problem> {
        self.0.late.vms()?.records().await?;
        self.vms().await
    }

    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem> {
        self.0.late.vms()?.grow_volume(growth, dry_run).await
    }

    fn privileges(&self, who: &Principal, target: &Target) -> Result<PrivilegeSet, Problem> {
        let roster = self.0.late.fleet()?.roster();
        let context = roster.auth(self.0.node.id, self.0.clock.now());
        Ok(effective_on(&context, who, target))
    }

    fn pool_target(&self, pool: Name) -> Result<Target, Problem> {
        let nodes = self.0.late.fleet()?.node_facts();
        Ok(Target::storage(pool, self.0.node.id, &nodes))
    }

    fn policy(&self) -> Result<Arc<Policy>, Problem> {
        Ok(self.0.late.access()?.policy())
    }

    fn settings(&self) -> Result<ImageSettings, Problem> {
        Ok(self.0.late.fleet()?.own_settings().images.clone())
    }

    async fn policy_about(&self, project: &Name) -> Result<Arc<Policy>, Problem> {
        hear_of_project(&self.0, project).await?;
        self.policy()
    }

    async fn peer_image(
        &self,
        node: NodeId,
        digest: &Sha256,
        name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        self.0.late.fleet()?.open_image(node, digest, name).await
    }
}

/// Work that roostd does on its own has no principal, and gets nothing beyond what it is about.
pub fn holds(
    world: &dyn World,
    who: Option<&Principal>,
    privilege: Privilege,
    target: &Target,
) -> Result<bool, Problem> {
    let Some(who) = who else {
        return Ok(false);
    };
    Ok(world.privileges(who, target)?.contains(&privilege))
}
