use anyhow::{Context as _, ensure};
use roost_api::{
    DesiredPower, MoveReply, MoveVm, NoBody, Node, NodePath, NodeRef, ProjectQuery, Vm, VmPath, ops,
};
use roost_client::{Client, ConnectOptions, ContextStore, Selection};
use roost_spec::VmPhase;
use roost_types::{Name, NodeId, VmId, VmRef};

use crate::{Instance, assert_vm_identity};

pub struct Lab {
    pub client: Client,
}

impl Lab {
    pub async fn local(node: &Instance) -> anyhow::Result<Self> {
        Ok(Self {
            client: node.client().await?,
        })
    }

    // Creating a VM before joining the second node avoids a placement constraint that
    // would subsequently prevent the VM from moving.
    pub async fn pair(home: &Instance, other: &Instance) -> anyhow::Result<Self> {
        home.add_node(other).await?;
        Self::local(home).await
    }

    pub async fn context(store: &ContextStore, name: Name) -> anyhow::Result<Self> {
        let client =
            Client::connect(&Selection::Context(name), store, ConnectOptions::default()).await?;
        Ok(Self { client })
    }

    pub async fn node(&self, selector: &str) -> anyhow::Result<Node> {
        let node = selector.parse()?;
        // A peer's cached status may predate the current backend configuration.
        let client = self.client.at(&node).await?;
        let path = NodePath { node };
        let query = ProjectQuery { project: None };
        Ok(client.call(&ops::NODE_GET, path, query, NoBody).await?)
    }

    pub fn vm(&self, id: VmId) -> VmHandle {
        VmHandle {
            client: self.client.clone(),
            id,
        }
    }
}

pub struct VmHandle {
    client: Client,
    pub id: VmId,
}

impl VmHandle {
    fn path(&self) -> VmPath {
        VmPath {
            vm: VmRef::Id(self.id),
        }
    }

    pub async fn show(&self) -> anyhow::Result<Vm> {
        let query = ProjectQuery { project: None };
        let vm = self
            .client
            .call(&ops::VM_GET, self.path(), query, NoBody)
            .await?;
        ensure!(
            vm.metadata.id == self.id.to_string(),
            "another VM answered for {}",
            self.id
        );
        Ok(vm)
    }

    pub async fn stopped_on(&self, node: NodeId) -> anyhow::Result<Vm> {
        let vm = self.show().await?;
        ensure!(
            vm.status.node.id == node,
            "{} is on {}, expected {node}",
            self.id,
            vm.status.node.id
        );
        ensure!(
            vm.status.phase == VmPhase::Stopped
                && vm.status.desired_power == DesiredPower::Stopped
                && vm.status.lock.is_none(),
            "{} must be stopped and unlocked on {node}",
            self.id
        );
        Ok(vm)
    }

    async fn request(&self, to: NodeId, dry_run: bool) -> anyhow::Result<MoveReply> {
        let body = MoveVm {
            to: NodeRef::Id(to),
            switch_backend: None,
            dry_run,
            cancel: false,
        };
        let query = ProjectQuery { project: None };
        Ok(self.client.move_vm(self.path(), query, body).await?)
    }

    pub async fn preflight(&self, from: NodeId, to: NodeId) -> anyhow::Result<MoveReply> {
        ensure!(from != to, "a move requires distinct nodes");
        let before = self.stopped_on(from).await?;
        let plan = self.request(to, true).await?;
        ensure!(
            plan.from == from && !plan.complete && !plan.unavailable && plan.blockers.is_empty(),
            "cannot move {} from {from} to {to}: {plan:?}",
            self.id
        );
        let after = self.stopped_on(from).await?;
        ensure!(
            before.metadata.resource_version == after.metadata.resource_version,
            "{} changed during the dry run",
            self.id
        );
        Ok(plan)
    }

    async fn move_to(&self, plan: MoveReply) -> anyhow::Result<Vm> {
        let moved = self.request(plan.to, false).await?;
        ensure!(
            moved
                == MoveReply {
                    complete: true,
                    ..plan
                },
            "unexpected move {moved:?}"
        );
        self.stopped_on(moved.to).await
    }

    pub async fn stopped_round_trip(&self, from: NodeId, to: NodeId) -> anyhow::Result<()> {
        let original = self.stopped_on(from).await?;
        let outbound = self.preflight(from, to).await?;
        let arrived = self.move_to(outbound).await;
        // The VM may have arrived even if the reply was lost. A fresh preflight
        // allows a return only if the expected destination now owns a stopped VM.
        let returning = async {
            let inbound = self.preflight(to, from).await?;
            self.move_to(inbound).await
        }
        .await;
        let returned = returning.with_context(|| {
            let outbound = arrived
                .as_ref()
                .err()
                .map_or(String::new(), |e| format!(" (outbound move failed: {e:#})"));
            format!(
                "check placement and locks of {} before resuming its return to {from}{outbound}",
                self.id
            )
        })?;
        for visit in [arrived?, returned] {
            assert_vm_identity(&original, &visit);
            assert_eq!(original.status.abi, visit.status.abi);
        }
        Ok(())
    }
}
