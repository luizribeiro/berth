//! Linux guests on Apple Silicon.

use roost_caps::{
    Cap, CapReport, CapSet, HostFacts, Limits, Need, PlatformFacts, Rejections, Unavailability,
};
use roost_lower::{
    Arg, BundleProgram, ControlPlan, LaunchPlan, LaunchProcess, LaunchResource, LaunchResourceKind,
    Lower, LowerInput, NativePlan, Probe, ProcessRole, ReadError, SocketFile, StopHints, VmmLimits,
    check, resources, slot_name,
};
use roost_spec::{FirmwareAbi, FirmwareKind, GuestAbi, SEED_SERIAL};
use roost_types::{
    Arch, DeviceSlot, Mac, MiB, Millis, SemVer, VZ_EFI_VARIABLE_STORE_BYTES, VolumeId,
};
use serde::{Deserialize, Serialize};

pub struct VzLower;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VzFacts {
    #[serde(default)]
    efi: bool,
    #[serde(default)]
    vsock: bool,
    #[serde(default)]
    seed: bool,
    #[serde(default)]
    pause: bool,
    #[serde(default)]
    nested: bool,
    direct_kernel: Option<bool>,
    min_vcpus: u16,
    max_vcpus: u16,
    #[serde(rename = "minMemoryMiB")]
    min_memory: MiB,
    #[serde(rename = "maxMemoryMiB")]
    max_memory: MiB,
}

fn caps(direct: bool, efi: bool, vsock: bool, seed: bool, pause: bool) -> CapSet {
    let mut caps: CapSet = [
        Cap::DiskSerial,
        Cap::StableMac,
        Cap::NestedOff,
        Cap::SerialConsole,
        Cap::ReadoptAfterControllerCrash,
        Cap::AcpiShutdown,
    ]
    .into();
    if direct {
        caps.insert(Cap::DirectKernel);
    }
    if efi {
        caps.extend([Cap::BootUefi, Cap::PersistentNvram]);
    }
    if vsock {
        caps.insert(Cap::VsockChannel);
    }
    if seed {
        caps.insert(Cap::CloudInit);
    }
    if pause {
        caps.insert(Cap::Pause);
    }
    caps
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nvram: Option<VolumeId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    vsock: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed: Option<VolumeId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pause: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    nested: bool,
}

impl VzPlan {
    pub fn is_efi(&self) -> bool {
        self.nvram.is_some()
    }

    pub fn validate_resources(&self, resources: &[LaunchResource]) -> Result<(), ReadError> {
        let resources = if let Some(volume) = self.nvram {
            let Some((store, disks)) = resources.split_first() else {
                return Err(ReadError("missing VZ EFI variable store".into()));
            };
            if store.slot != slot_name("nvram")
                || store.kind != (LaunchResourceKind::Nvram { volume })
                || self.disks.is_empty()
            {
                return Err(ReadError(
                    "invalid VZ EFI variable store or boot disk".into(),
                ));
            }
            disks
        } else {
            resources
        };
        let resources = if let Some(volume) = self.seed {
            let Some((seed, disks)) = resources.split_last() else {
                return Err(ReadError("missing VZ cloud-init seed".into()));
            };
            if seed.slot != slot_name("seed") || seed.kind != (LaunchResourceKind::Seed { volume })
            {
                return Err(ReadError("invalid VZ cloud-init seed".into()));
            }
            disks
        } else {
            resources
        };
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
        if self.nested {
            args.push(Arg::Lit("--nested".into()));
        }
        if let Some((_, mac)) = &self.nic {
            args.extend([Arg::Lit("--mac".into()), Arg::Lit(mac.to_string())]);
        }
        if self.is_efi() {
            args.extend([
                Arg::Lit("--efi-variable-store".into()),
                Arg::Fd(slot_name("nvram")),
            ]);
        }
        if self.vsock {
            args.extend([
                Arg::Lit("--vsock".into()),
                Arg::RuntimePath(SocketFile::VsockBase),
            ]);
        }
        let mut disks: Vec<_> = self.disks.iter().enumerate().collect();
        if self.is_efi() {
            disks.sort_by_key(|(_, disk)| !disk.slot.is_root());
        }
        for (index, disk) in disks {
            args.extend([
                Arg::Lit("--disk".into()),
                Arg::Lit(disk.serial.clone()),
                Arg::Lit(if disk.read_only { "ro" } else { "rw" }.into()),
                Arg::Fd(slot_name(&format!("disk-{index}"))),
            ]);
        }
        if self.seed.is_some() {
            args.extend([
                Arg::Lit("--disk".into()),
                Arg::Lit(SEED_SERIAL.into()),
                Arg::Lit("ro".into()),
                Arg::Fd(slot_name("seed")),
            ]);
        }
        args
    }

    fn abi(&self) -> GuestAbi {
        GuestAbi {
            machine: if self.is_efi() {
                "vz-efi-arm64"
            } else {
                "vz-linux-arm64"
            }
            .parse()
            .expect("valid machine type"),
            cpu_model: "host".into(),
            nested: self.nested,
            memory: self.memory,
            vcpus: self.vcpus,
            firmware: FirmwareAbi {
                code_size: 0,
                vars_size: if self.is_efi() {
                    VZ_EFI_VARIABLE_STORE_BYTES
                } else {
                    0
                },
            },
            // The framework assigns the bus addresses itself.
            pci: Vec::new(),
            macs: self.nic.iter().cloned().collect(),
            disk_serials: self
                .disks
                .iter()
                .map(|disk| (disk.slot.clone(), disk.serial.clone()))
                .chain(
                    self.seed
                        .map(|_| ("seed".parse().expect("valid seed slot"), SEED_SERIAL.into())),
                )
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
        let mut active = caps(
            !self.is_efi(),
            self.is_efi(),
            self.vsock,
            self.seed.is_some(),
            self.pause,
        );
        if self.nested {
            active.remove(&Cap::NestedOff);
            active.insert(Cap::Nested);
        }
        active
    }
}

impl Lower for VzLower {
    const ID: &'static str = "vz";
    const PROBE: Option<Probe> = Some(Probe {
        program: BundleProgram::VmmProxy,
        args: &["probe-vz"],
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
        let mut available = caps(
            facts.native.direct_kernel.unwrap_or(true),
            facts.native.efi,
            facts.native.vsock,
            facts.native.seed,
            facts.native.pause,
        );
        if facts.native.nested {
            available.insert(Cap::Nested);
        }
        let mut report = CapReport::new(available, facts.limits);
        if facts.native.direct_kernel == Some(false) && !facts.native.efi {
            report.blocked.push(Unavailability::MissingProgram(
                "the VZ helper lacks EFI and the bundle has no kernel and initrd".into(),
            ));
        }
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
        let efi = spec.firmware == FirmwareKind::Uefi;
        if efi && spec.disks.is_empty() {
            errors.push("disks", Need::ConsistentSpec, "VZ EFI requires a boot disk");
        }
        if spec.seed.is_some()
            && spec
                .identity
                .disk_serials
                .values()
                .any(|s| s == SEED_SERIAL)
        {
            errors.push(
                "disks",
                Need::ConsistentSpec,
                "a disk serial is reserved for the cloud-init seed",
            );
        }
        errors.into_result()?;
        let native = VzPlan {
            nvram: efi.then_some(spec.nvram),
            seed: spec.seed,
            vsock: limits.vsock,
            pause: limits.pause,
            nested: spec.nested,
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
                .filter(|r| {
                    matches!(
                        r.kind,
                        LaunchResourceKind::Volume { .. } | LaunchResourceKind::Seed { .. }
                    ) || efi && matches!(r.kind, LaunchResourceKind::Nvram { .. })
                })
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
