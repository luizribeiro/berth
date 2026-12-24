use berth_api::Problem;
use berth_ops::{OwnVolume, Rendered};
use berth_privd_proto::{PoolId, VolumeOp};
use berth_spec::{DiskSource, ResolvedDisk, ResolvedForward, ResolvedNic, ResolvedVmSpec, VmSpec};
use berth_store::Expect;
use berth_types::{DeviceSlot, ImageFormat, Incarnation, Millis, Name, VmId};

use crate::{Node, internal, records::VmRow};

pub fn graceful(spec: &VmSpec) -> Millis {
    Millis(u64::from(spec.stop.graceful_timeout_seconds) * 1_000)
}

/// What a spec may ask for but this node cannot do yet. Refused before anything is reserved, so
/// nobody gets a VM that lacks what its spec promises.
pub fn check_supported(spec: &VmSpec) -> Result<(), Problem> {
    let missing = [
        (
            spec.disks
                .values()
                .any(|disk| disk.source != DiskSource::Blank),
            "disks from images and volumes",
        ),
        (spec.cloud_init.is_some(), "cloud-init"),
        (spec.delegate.is_some(), "delegation"),
        (spec.ttl_seconds.is_some(), "a time to live"),
    ];
    match missing.into_iter().find(|(wanted, _)| *wanted) {
        Some((_, what)) => Err(Problem::not_implemented(what)),
        None => Ok(()),
    }
}

impl VmRow {
    /// Everything that was made for this VM alone.
    pub fn own_volumes(&self) -> Vec<OwnVolume> {
        let disks = self.disks.values().copied();
        std::iter::once(self.nvram)
            .chain(disks)
            .map(|id| OwnVolume { id, keep: false })
            .collect()
    }

    fn resolve(&self, node: &Node) -> Result<ResolvedVmSpec, Problem> {
        let spec = &self.spec;
        let disks = spec.disks.iter().map(|(name, disk)| {
            let volume = self.disks.get(name).copied();
            let (Some(volume), Some(size)) = (volume, disk.size) else {
                return Err(internal(format!("the disk {name} has no volume")));
            };
            Ok(ResolvedDisk {
                slot: DeviceSlot::disk(name),
                volume,
                format: ImageFormat::Raw,
                base: None,
                size,
                read_only: disk.read_only,
                boot_order: disk.boot_order,
            })
        });
        let mut hosts = self.forwards.iter();
        let nics = spec.nics.iter().map(|(name, nic)| ResolvedNic {
            slot: DeviceSlot::nic(name),
            forwards: (nic.forwards.values())
                .zip(&mut hosts)
                .map(|(forward, host)| ResolvedForward {
                    protocol: forward.protocol,
                    host: *host,
                    guest_port: forward.guest_port,
                })
                .collect(),
        });
        Ok(ResolvedVmSpec {
            vm: self.id,
            name: self.name.clone(),
            generation: self.generation,
            incarnation: Incarnation::new(node.deps.clock.now(), rand::random()),
            class: spec.class,
            arch: spec.arch.unwrap_or(node.platform.arch),
            vcpus: spec.cpu.vcpus,
            cpu_model: spec.cpu.model.clone(),
            memory: spec.memory.mib,
            nvram: self.nvram,
            seed: None,
            disks: disks.collect::<Result<_, _>>()?,
            nics: nics.collect(),
            identity: self.identity.clone(),
        })
    }

    fn volume_ops(&self) -> Result<Vec<VolumeOp>, Problem> {
        let vm = self.id;
        let mut ops = vec![VolumeOp::CreateNvram {
            id: self.nvram,
            vm,
            pool: PoolId(Name::default_storage()),
        }];
        for (name, disk) in &self.spec.disks {
            let (Some(id), Some(size)) = (self.disks.get(name).copied(), disk.size) else {
                return Err(internal(format!("the disk {name} has no volume")));
            };
            ops.push(VolumeOp::CreateBlank {
                id,
                vm: Some(vm),
                pool: PoolId(disk.storage.clone()),
                size,
            });
        }
        Ok(ops)
    }
}

impl Node {
    /// Makes the first launch of a VM, and remembers the virtual hardware that it gives the guest.
    pub async fn render(&self, vm: VmId) -> Result<Rendered, Problem> {
        let row = self.row(vm).await?.record;
        let (launch, pin) = self
            .platform
            .launch(&row.resolve(self)?, graceful(&row.spec))?;
        if row.abi.as_ref().is_some_and(|old| *old != pin) {
            return Err(internal("the VM's virtual hardware would change"));
        }
        self.deps
            .store
            .write(move |tx| {
                if let Some(mut stored) = tx.get::<VmRow>(&vm.to_string())? {
                    stored.record.abi = Some(pin);
                    tx.put(&stored.record, Expect::Version(stored.version))?;
                }
                Ok(())
            })
            .await?;
        Ok(Rendered {
            volumes: row.volume_ops()?,
            launch: Box::new(launch),
        })
    }
}
