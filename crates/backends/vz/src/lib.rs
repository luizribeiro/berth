//! Direct Linux boot on Apple Silicon.

use berth_caps::{
    Cap, CapReport, CapSet, HostFacts, Limits, Need, PlatformFacts, Rejections, Unavailability,
};
use berth_lower::{
    Arg, BundleProgram, ControlPlan, LaunchPlan, LaunchProcess, LaunchResource, LaunchResourceKind,
    Lower, LowerInput, NativePlan, Probe, ProcessRole, ReadError, StopHints, VmmLimits, check,
    resources, slot_name,
};
use berth_spec::{FirmwareAbi, GuestAbi};
use berth_types::{Arch, DeviceSlot, Mac, MiB, Millis, SemVer, VolumeId};
use serde::{Deserialize, Serialize};

pub struct VzLower;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VzFacts {
    min_vcpus: u16,
    max_vcpus: u16,
    #[serde(rename = "minMemoryMiB")]
    min_memory: MiB,
    #[serde(rename = "maxMemoryMiB")]
    max_memory: MiB,
}

fn caps() -> CapSet {
    [
        Cap::DirectKernel,
        Cap::DiskSerial,
        Cap::StableMac,
        Cap::NestedOff,
        Cap::SerialConsole,
        Cap::ReadoptAfterControllerCrash,
        Cap::AcpiShutdown,
    ]
    .into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Disk {
    slot: DeviceSlot,
    volume: VolumeId,
    serial: String,
    read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VzPlan {
    vcpus: u16,
    memory: MiB,
    nic: Option<(DeviceSlot, Mac)>,
    disks: Vec<Disk>,
}

impl VzPlan {
    pub fn validate_resources(&self, resources: &[LaunchResource]) -> Result<(), ReadError> {
        if self.disks.len() != resources.len() {
            return Err(ReadError("wrong number of VZ disk resources".into()));
        }
        for (index, (expected, resource)) in self.disks.iter().zip(resources).enumerate() {
            if resource.slot != slot_name(&format!("disk-{index}"))
                || !matches!(
                    &resource.kind,
                    LaunchResourceKind::Volume { disk, volume, writable, .. }
                        if disk == &expected.slot && *volume == expected.volume && *writable != expected.read_only
                )
            {
                return Err(ReadError(format!(
                    "wrong VZ volume or access for disk {}",
                    expected.slot
                )));
            }
        }
        Ok(())
    }

    pub fn args(&self) -> Vec<Arg> {
        let mut args = vec![
            Arg::Lit("--vcpus".into()),
            Arg::Lit(self.vcpus.to_string()),
            Arg::Lit("--memory-mib".into()),
            Arg::Lit(self.memory.to_string()),
        ];
        if let Some((_, mac)) = &self.nic {
            args.extend([Arg::Lit("--mac".into()), Arg::Lit(mac.to_string())]);
        }
        for (index, disk) in self.disks.iter().enumerate() {
            args.extend([
                Arg::Lit("--disk".into()),
                Arg::Lit(disk.serial.clone()),
                Arg::Lit(if disk.read_only { "ro" } else { "rw" }.into()),
                Arg::Fd(slot_name(&format!("disk-{index}"))),
            ]);
        }
        args
    }

    fn abi(&self) -> GuestAbi {
        GuestAbi {
            machine: "vz-linux-arm64".parse().expect("valid machine type"),
            cpu_model: "host".into(),
            nested: false,
            memory: self.memory,
            vcpus: self.vcpus,
            firmware: FirmwareAbi {
                code_size: 0,
                vars_size: 0,
            },
            // The framework assigns the bus addresses itself.
            pci: Vec::new(),
            macs: self.nic.iter().cloned().collect(),
            disk_serials: self
                .disks
                .iter()
                .map(|disk| (disk.slot.clone(), disk.serial.clone()))
                .collect(),
            smbios_uuid: None,
            vmgenid: None,
        }
    }
}

impl NativePlan for VzPlan {
    fn process(&self) -> LaunchProcess {
        // The runner needs the device slots to verify the pin. The Swift helper only knows their order.
        let plan = serde_json::to_string(self).expect("a VZ plan has only strings and integers");
        LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Vz,
            argv: vec![Arg::Lit(plan)],
        }
    }

    fn from_process(process: &LaunchProcess) -> Result<Self, ReadError> {
        let LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Vz,
            argv,
        } = process
        else {
            return Err(ReadError("expected a VZ launch".into()));
        };
        let [Arg::Lit(plan)] = &argv[..] else {
            return Err(ReadError("expected one VZ plan".into()));
        };
        serde_json::from_str(plan).map_err(|e| ReadError(format!("invalid VZ plan: {e}")))
    }

    fn control(&self) -> ControlPlan {
        ControlPlan::InProcess
    }

    fn caps(&self) -> CapSet {
        caps()
    }
}

impl Lower for VzLower {
    const ID: &'static str = "vz";
    const PROBE: Option<Probe> = Some(Probe {
        program: BundleProgram::Vz,
        args: &["probe"],
        input: "",
    });
    type Native = VzPlan;
    type Facts = VzFacts;

    fn interpret(host: &HostFacts, probe: &[u8]) -> Result<PlatformFacts<VzFacts>, ReadError> {
        let native: VzFacts = serde_json::from_slice(probe)
            .map_err(|e| ReadError(format!("invalid VZ probe: {e}")))?;
        if native.min_vcpus == 0
            || native.min_vcpus > native.max_vcpus
            || native.min_memory.0 == 0
            || native.min_memory > native.max_memory
        {
            return Err(ReadError("invalid Virtualization.framework limits".into()));
        }
        Ok(PlatformFacts {
            backend: Self::ID.parse().expect("valid backend id"),
            vmm_version: SemVer::new(0, 0, 0),
            host: host.clone(),
            limits: Limits {
                max_vcpus: native.max_vcpus.min(host.cpu.threads),
                max_memory: native.max_memory.min(host.memory),
                max_disks: 16,
                max_nics: 1,
            },
            native,
        })
    }

    fn declared(facts: &PlatformFacts<VzFacts>) -> CapReport {
        let mut report = CapReport::new(caps(), facts.limits);
        if facts.host.arch != Arch::Aarch64 {
            report.blocked.push(Unavailability::WrongHost(
                "vz requires Apple Silicon".into(),
            ));
        }
        report
    }

    fn lower(input: &LowerInput<'_, VzFacts>) -> Result<LaunchPlan<VzPlan>, Rejections> {
        let spec = input.spec;
        let mut errors = check(input, &Self::declared(input.facts));
        let limits = &input.facts.native;
        if spec.vcpus < limits.min_vcpus {
            errors.push(
                "cpu.vcpus",
                Need::ConsistentSpec,
                format!("vz requires at least {} vCPUs", limits.min_vcpus),
            );
        }
        if spec.memory < limits.min_memory {
            errors.push(
                "memory.mib",
                Need::ConsistentSpec,
                format!("vz requires at least {} MiB", limits.min_memory),
            );
        }
        if spec.seed.is_some() {
            errors.push(
                "cloudInit",
                Need::ConsistentSpec,
                "vz does not support a cloud-init seed",
            );
        }
        if spec.nics.iter().any(|nic| !nic.forwards.is_empty()) {
            errors.push(
                "nics",
                Need::ConsistentSpec,
                "VZ NAT does not support port forwarding",
            );
        }
        errors.into_result()?;
        let native = VzPlan {
            vcpus: spec.vcpus,
            memory: spec.memory,
            nic: spec
                .nics
                .first()
                .map(|nic| (nic.slot.clone(), spec.identity.macs[&nic.slot])),
            disks: spec
                .disks
                .iter()
                .map(|disk| Disk {
                    slot: disk.slot.clone(),
                    volume: disk.volume,
                    serial: spec.identity.disk_serials[&disk.slot].clone(),
                    read_only: disk.read_only,
                })
                .collect(),
        };
        Ok(LaunchPlan {
            backend: Self::ID.into(),
            platform_rev: 1,
            abi: native.abi(),
            native,
            resources: resources(spec, &[])
                .into_iter()
                .filter(|r| matches!(r.kind, LaunchResourceKind::Volume { .. }))
                .collect(),
            sidecars: vec![],
            net: None,
            limits: VmmLimits {
                memory_max: Self::memory_max(spec.memory, spec.vcpus.into()),
                tasks_max: 256,
                nofile: 1024,
            },
            stop: StopHints {
                quit_grace: Millis(5_000),
            },
            bringup_timeout: Millis(60_000),
        })
    }

    fn memory_max(memory: MiB, _vcpus: u32) -> MiB {
        memory.saturating_add(MiB(512))
    }

    fn readback(native: &VzPlan) -> Result<GuestAbi, ReadError> {
        Ok(native.abi())
    }
}

#[cfg(test)]
mod tests;
