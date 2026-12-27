use std::sync::Arc;

use roost_api::{Applied, DesiredPower, Problem, ProblemCode, SwitchBackend, Vm};
use roost_auth::{Permit, Privilege};
use roost_caps::BackendId;
use roost_ops::OwnVolume;
use roost_service::{About, WriteOptions, settings};
use roost_spec::{FirmwareKind, code};
use roost_store::{StoreError, Versioned};
use roost_types::Generation;

use crate::{
    Node,
    definition::unprocessable,
    operations::locked,
    reconfigure::{check_manager, version},
};

fn conflict(detail: &str) -> Problem {
    Problem::new(ProblemCode::Conflict, detail)
}

pub fn portable_efi(spec: &roost_spec::CompleteSpec) -> Result<(), Problem> {
    if !spec.portable_arm64() || spec.firmware.kind != FirmwareKind::Uefi {
        return Err(unprocessable(
            "placement.profile",
            code::CONFLICT,
            "only VMs created with the arm64-linux-v1 profile and EFI can switch backends",
        ));
    }
    if spec.disks.is_empty() {
        return Err(conflict("a VM needs a boot disk to switch backends"));
    }
    Ok(())
}

pub fn retarget(next: &mut crate::records::Definition, to: BackendId) -> Result<(), Problem> {
    let generation = next
        .generation
        .0
        .checked_add(1)
        .ok_or_else(|| conflict("the VM generation is exhausted"))?;
    let placement = next.spec.placement_mut();
    placement.require.backend = Some(to);
    placement.prefer.backend = None;
    next.abi = None;
    next.generation = Generation(generation);
    Ok(())
}

impl Node {
    pub async fn switch_backend(
        self: &Arc<Self>,
        permit: &Permit,
        switch: SwitchBackend,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        permit.require_also(Privilege::VmPower)?;
        permit.require_also(Privilege::VmCredentials)?;
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        let options = options.permitted_by(permit);
        check_manager(&stored.record, &options)?;
        match &options.if_match {
            Some(expected) if version(expected)? != stored.version => {
                return Err(StoreError::Stale.into());
            }
            None if !options.dry_run => {
                return Err(Problem::new(
                    ProblemCode::PreconditionFailed,
                    "a backend switch requires If-Match with the VM's current resource version",
                ));
            }
            _ => {}
        }
        let old = &stored.record;
        if let Some(lock) = &old.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        let units = self.units().await?;
        if old.desired_power != DesiredPower::Stopped
            || units
                .iter()
                .any(|unit| unit.vm == vm && (!unit.vmm.is_down() || !unit.net.is_down()))
        {
            return Err(conflict("stop the VM before switching backends"));
        }
        if old.spec().autostart().is_some() {
            return Err(conflict(
                "disable autostart so the host cannot start the VM during the switch",
            ));
        }
        portable_efi(old.spec())?;
        if old.running.is_some()
            || !old.definition.applied
            || old.definition.unchecked.is_some()
            || self.launch_on_host(vm).await? != Some(old.definition.launch)
        {
            return Err(conflict(
                "the VM has a pending change or missing launch, start and stop it first",
            ));
        }
        if old.is_over(self.deps.clock.now()) {
            return Err(conflict(
                "extend the VM's lifetime before switching backends",
            ));
        }
        let pin = old
            .definition
            .abi
            .as_ref()
            .ok_or_else(|| conflict("the VM has no hardware pin"))?;
        let current = pin
            .backend
            .parse::<BackendId>()
            .map_err(|_| conflict("the VM's recorded backend is invalid"))?;
        if current == switch.to {
            let object = self.view(stored, &units).await?;
            return Ok(Applied {
                changed: false,
                object,
            });
        }
        if !switch.reset_efi && !options.dry_run {
            return Err(unprocessable(
                "switchBackend.resetEfi",
                code::REQUIRED,
                "confirm resetEfi to replace the EFI variables, including boot entries. The guest needs a fallback bootloader",
            ));
        }

        // A switch preserves every grant, including optional devices the guest already
        // sees. A fresh definition could grant a different set of devices.
        let mut row = old.clone();
        let launch = row.next_launch();
        let next = &mut row.definition;
        retarget(next, switch.to)?;
        next.nvram = self.new_volume();
        next.nvram_from = None;
        next.launch = launch;
        next.runtime = self.platform.runtime;
        next.applied = false;
        next.abi = Some(self.check_hardware(vm, &row.name, next, None)?);

        // The apply step commits the new launch. Until then the undo journal
        // can put the old definition and its original EFI store back together.
        row.drop.push(OwnVolume {
            id: old.definition.nvram,
            keep: false,
        });
        let here = settings::Here::now(&self.deps)?;
        let part = self.part_of(next, &here.levels_of(&row.project)).await?;
        row.signed = self.signed_with(&row, row.spec())?;
        let object = if options.dry_run {
            let mut ledger = self.state().ledger.clone();
            self.hold_more(&mut ledger, &mut row, Some(&part))?;
            self.view(
                Versioned {
                    version: stored.version,
                    record: row,
                },
                &units,
            )
            .await?
        } else {
            self.carry_out(stored, row, Vec::new(), Some(part), None)
                .await?;
            self.view(self.row(vm).await?, &self.units().await?).await?
        };
        Ok(Applied {
            changed: true,
            object,
        })
    }
}
