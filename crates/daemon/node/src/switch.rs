use std::sync::Arc;

use roost_api::{Applied, DesiredPower, Problem, ProblemCode, SwitchBackend, Vm};
use roost_auth::{Permit, Privilege};
use roost_caps::BackendId;
use roost_ops::OwnVolume;
use roost_service::{About, WriteOptions, settings};
use roost_spec::{CompleteSpec, CpuModel, FirmwareKind, Issues, code};
use roost_store::{StoreError, Versioned};
use roost_types::{Arch, Generation};

use crate::{
    Node, conflict,
    definition::unprocessable,
    operations::locked,
    reconfigure::{check_manager, version},
};

// A VM may inherit its architecture, so checking the spec alone could allow a cross-architecture reset.
pub fn check_reset(
    spec: &CompleteSpec,
    hosts: impl IntoIterator<Item = Arch>,
) -> Result<(), Problem> {
    let mut issues = Issues::default();
    let mut reject = |test, path: &str, needed: &str| {
        if test {
            let message = format!("resetting EFI requires {needed}");
            issues.add(path, code::CONFLICT, message);
        }
    };
    reject(
        spec.arch
            .into_iter()
            .chain(hosts)
            .any(|arch| arch != Arch::Aarch64),
        "arch",
        "an ARM64 guest on ARM64 hosts",
    );
    reject(
        spec.firmware.kind != FirmwareKind::Uefi,
        "firmware.kind",
        "a guest that boots through EFI",
    );
    reject(spec.disks.is_empty(), "disks", "a boot disk");
    reject(
        *spec.cpu_model() != CpuModel::Host,
        "cpu.model",
        "the CPU model of the host",
    );
    reject(
        spec.nested(),
        "cpu.nested",
        "nested virtualization to be off",
    );
    issues.finish().map_err(Problem::unprocessable)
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
        check_reset(old.spec(), [self.platform.arch])?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_reset_needs_an_arm64_efi_guest_and_names_each_field_in_the_way() {
        use Arch::{Aarch64, X86_64};
        let root = json!({ "root": { "source": "blank", "size": 1 } });
        for (spec, hosts, expected) in [
            (json!({ "disks": root }), &[X86_64][..], &["arch"][..]),
            (json!({ "disks": root }), &[Aarch64, X86_64], &["arch"]),
            (json!({ "disks": root }), &[Aarch64], &[]),
            (
                json!({ "disks": root, "arch": "aarch64" }),
                &[Aarch64, Aarch64],
                &[],
            ),
            (
                json!({ "disks": root, "arch": "x86_64" }),
                &[Aarch64],
                &["arch"],
            ),
            (
                json!({
                    "firmware": { "kind": "linux" },
                    "cpu": { "model": "EPYC-v4", "nested": true },
                }),
                &[Aarch64],
                &["firmware.kind", "disks", "cpu.model", "cpu.nested"],
            ),
        ] {
            let complete = CompleteSpec::built_in(serde_json::from_value(spec.clone()).unwrap());
            let checked = check_reset(&complete, hosts.iter().copied());
            let fields = checked.err().map(|p| p.fields).unwrap_or_default();
            let paths: Vec<_> = fields.iter().map(|field| field.path.as_str()).collect();
            assert_eq!(paths, expected, "{spec}");
        }
    }
}
