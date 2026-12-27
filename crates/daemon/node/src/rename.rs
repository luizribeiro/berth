use std::sync::Arc;

use roost_api::{EventAction, Problem, ProblemCode};
use roost_auth::Permit;
use roost_service::About;
use roost_store::{StoreError, Tx, Versioned};
use roost_types::{Name, VmId};

use crate::{
    Node,
    operations::{event, locked},
    records::VmRow,
};

impl Node {
    /// Everything of roost knows a VM by its id, except for people and managers.
    pub async fn rename(
        self: &Arc<Self>,
        permit: &Permit,
        name: Name,
    ) -> Result<Versioned<VmRow>, Problem> {
        let vm = permit.vm_id()?;
        loop {
            match self.try_rename(vm, &name).await {
                // Somebody else has changed the VM since this looked.
                Err(problem) if problem.code == ProblemCode::PreconditionFailed => {}
                renamed => {
                    renamed?;
                    return self.row(vm).await;
                }
            }
        }
    }

    async fn try_rename(self: &Arc<Self>, vm: VmId, name: &Name) -> Result<(), Problem> {
        let unit = self.unit(vm).await?;
        let stored = self.row(vm).await?;
        // If the host did not get what the guest shall read, whoever asks again wants that.
        if stored.record.name == *name && stored.record.definition.applied {
            return Ok(());
        }
        if let Some(manager) = &stored.record.manager {
            let detail = format!(
                "{manager} manages this VM and knows it by its name, so it would make another one"
            );
            return Err(Problem::new(ProblemCode::ManagedByOther, detail));
        }
        if let Some(lock) = &stored.record.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let mut row = stored.record.clone();
        row.name = name.clone();
        row.signed = self.signed_with(&row, row.spec())?;
        let cloud_init = row.spec().cloud_init.as_ref();
        let has_own = cloud_init.is_some_and(|cloud_init| cloud_init.hostname.is_some());
        // The guest reads its host name from the seed when it boots.
        if !has_own && row.definition.seed.is_some() {
            row.running = unit.as_ref().and_then(|unit| row.running_as(unit));
            row.definition.launch = row.next_launch();
            row.definition.applied = false;
        }
        self.carry_out(stored, row, Vec::new(), None, unit.as_ref())
            .await
    }

    /// Part of every step that changes a VM: two could want the same name at the same time. Returns
    /// whether it is a new one.
    pub fn take_name(
        &self,
        tx: &mut Tx<'_>,
        before: &Name,
        row: &VmRow,
    ) -> Result<bool, StoreError> {
        if row.name == *before {
            return Ok(false);
        }
        crate::moving::check_incoming(tx, row)?;
        let (others, _) = tx.list_readable::<VmRow>()?;
        let mut others = others.iter().map(|other| &other.record);
        let is_taken = others.any(|other| other.is_named(&row.project, &row.name));
        if is_taken || self.is_promised(&row.project, &row.name) {
            return Err(StoreError::Exists);
        }
        let (now, message) = (self.deps.clock.now(), format!("renamed, it was {before}"));
        tx.append_event(event(row, now, EventAction::Updated, &message))?;
        Ok(true)
    }
}
