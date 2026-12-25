//! VMs that belong to a manager, which knows them by their names and not by their ids.

use berth_api::{Problem, ProblemCode, VmCreated};
use berth_service::ManagedBinding;
use berth_store::Expect;
use berth_types::{Name, NodeId, VmRef};

use super::{Fate, Placing, unknown};
use crate::{FleetNode, records::BindingRecord};

impl FleetNode {
    /// The same manager gets the VM of its first request, whatever id it chose this time.
    pub(super) async fn create_managed(
        &self,
        mut placing: Placing<'_>,
        manager: Name,
        project: Name,
        name: Name,
    ) -> Result<VmCreated, Problem> {
        let key = ManagedBinding::key(&manager, &project, &name);
        let _one_at_a_time = self.gate(format!("managed/{key}")).lock_owned().await;
        let vm = placing.ask.vm;
        if let Some(bound) = self.binding(key.clone()).await?
            && bound.vm != vm
            && let Some(node) = self.bound_node(&bound).await?
        {
            self.bind(ManagedBinding {
                node: Some(node),
                ..bound.clone()
            })
            .await?;
            placing.reserve.vm = bound.vm;
            if node == self.deps.node.id {
                // An earlier request of the same manager made it, maybe for another user.
                let vms = self.deps.late.vms()?;
                let target = vms.target(&VmRef::Id(bound.vm), &project).await?;
                self.may_see(placing.caller, &target)?;
            }
            return self.created_at(node, &placing.reserve).await;
        }
        let mut binding = ManagedBinding {
            manager,
            project,
            name,
            vm,
            node: None,
            body: placing.ask.create,
        };
        self.bind(binding.clone()).await?;
        let created = self.create_once(placing).await?;
        binding.node = Some(created.vm.status.node.id);
        self.bind(binding).await?;
        Ok(created)
    }

    async fn binding(&self, key: String) -> Result<Option<ManagedBinding>, Problem> {
        let row = self
            .deps
            .store
            .read(move |tx| tx.get::<BindingRecord>(&key));
        Ok(row.await?.map(|row| row.record.0))
    }

    async fn bind(&self, binding: ManagedBinding) -> Result<(), Problem> {
        let record = BindingRecord(binding);
        let written = self
            .deps
            .store
            .write(move |tx| tx.put(&record, Expect::Any));
        Ok(written.await.map(drop)?)
    }

    /// Where the VM of a binding is now. `None` only if it is certain that there is no such VM in
    /// the project, which may be a later one of that name.
    async fn bound_node(&self, bound: &ManagedBinding) -> Result<Option<NodeId>, Problem> {
        let mut placed = None;
        if let Some(commit) = self.commit_of(bound.vm).await? {
            match self.fate(&commit).await {
                Fate::Placed(record) => placed = Some(record),
                Fate::Gone => {}
                Fate::Unknown(why) => {
                    return Err(unknown(&self.called(commit.node), bound.vm, &why));
                }
            }
        }
        let found = match placed {
            Some(record) => Ok(record),
            None => self.find_vm(&VmRef::Id(bound.vm), &bound.project).await,
        };
        match found {
            Ok(found) => {
                let (record, roster) = (found.peek_unverified()?, self.replica.roster());
                let is_there = roster.policy().is_in(&record.project, &bound.project);
                Ok(is_there.then_some(record.node))
            }
            Err(problem) if problem.code == ProblemCode::NotFound => Ok(None),
            Err(problem) => Err(problem),
        }
    }

    pub(crate) async fn find_managed(
        &self,
        manager: &Name,
        project: &Name,
        name: &Name,
    ) -> Result<NodeId, Problem> {
        let key = ManagedBinding::key(manager, project, name);
        if let Some(bound) = self.binding(key).await?
            && let Some(node) = self.bound_node(&bound).await?
        {
            return Ok(node);
        }
        let found = self.find_vm(&VmRef::Name(name.clone()), project).await?;
        let node = found.peek_unverified()?.node;
        let detail = format!("the VM {name} exists on {node} and {manager} did not create it");
        Err(Problem::new(ProblemCode::ExistsUnmanaged, detail).with_hint("adopt=true"))
    }
}
