use std::{collections::BTreeMap, sync::Arc};

use roost_api::{DesiredPower, Operation, Problem, ProblemCode, VmSnapshot, VmSnapshots, ops};
use roost_auth::{Permit, Privilege, Target};
use roost_ops::{Define, OwnVolume, SnapshotCopy, VmOp};
use roost_privd_proto::PoolId;
use roost_service::{About, settings};
use roost_spec::{AbiPin, FirmwareKind, GuestIdentity};
use roost_store::StoreError;
use roost_types::{GiB, Name, StorageCapability, VolumeId};
use serde::{Deserialize, Serialize};

use crate::{
    Node,
    backups::how_left,
    conflict,
    operations::{Change, locked},
    reconfigure::version,
    records::{Before, DiskRow, Inherited, Made, VmRow},
};

const MAX_SNAPSHOTS: usize = 32;
const CREATE: &str = ops::VM_SNAPSHOT_CREATE.spec.id;
const RESTORE: &str = ops::VM_SNAPSHOT_RESTORE.spec.id;
const DELETE: &str = ops::VM_SNAPSHOT_DELETE.spec.id;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub info: VmSnapshot,
    pub default_pool: GiB,
    abi: AbiPin,
    identity: GuestIdentity,
    disks: BTreeMap<Name, DiskRow>,
    nvram: Option<VolumeId>,
}

fn missing() -> Problem {
    Problem::new(
        ProblemCode::NotFound,
        "there is no snapshot with that name on this VM",
    )
}

impl Snapshot {
    fn volumes(&self) -> impl Iterator<Item = VolumeId> + '_ {
        self.disks
            .values()
            .map(|disk| disk.volume)
            .chain(self.nvram)
    }
}

impl Node {
    pub async fn snapshots(&self, permit: &Permit) -> Result<VmSnapshots, Problem> {
        permit.require(ops::VM_SNAPSHOT_LIST.spec.id)?;
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        Ok(VmSnapshots {
            vm,
            resource_version: stored.version.0.to_string(),
            snapshots: stored
                .record
                .snapshots
                .into_values()
                .map(|s| s.info)
                .collect(),
        })
    }

    pub async fn snapshot(
        self: &Arc<Self>,
        permit: &Permit,
        name: Name,
        seen: &str,
    ) -> Result<Operation, Problem> {
        permit.require_also(Privilege::VmCredentials)?;
        let action = permit.op();
        match action {
            CREATE | DELETE => {}
            RESTORE => {
                permit.require_also(Privilege::VmConfigure)?;
                permit.require_also(Privilege::VmPower)?;
            }
            _ => {
                return Err(Problem::new(
                    ProblemCode::Forbidden,
                    "expected a snapshot request",
                ));
            }
        }
        let vm = permit.vm_id()?;
        let stored = self.row(vm).await?;
        if stored.version != version(seen)? {
            return Err(StoreError::Stale.into());
        }
        let mut row = stored.record;
        if let Some(lock) = &row.lock {
            return Err(locked(lock, self.deps.clock.now()));
        }
        if row.spec().lifetime().is_ephemeral() {
            return Err(conflict(
                "an ephemeral VM cannot use snapshots; `roost vm set --keep` makes it persistent",
            ));
        }
        if row.manager.is_some() || row.chain.is_child() {
            return Err(conflict(
                "only unmanaged, independent VMs can use snapshots",
            ));
        }
        let units = self.units().await?;
        if row.desired_power != DesiredPower::Stopped
            || row.running.is_some()
            || units.iter().any(|unit| {
                unit.vm == vm
                    && (!unit.vmm.is_down() || !unit.net.is_down() || !unit.proxy.is_down())
            })
        {
            return Err(conflict("stop the VM before changing its snapshots"));
        }
        if row.spec().autostart().is_some() {
            return Err(conflict(
                "disable autostart so the host cannot start the VM during a snapshot operation",
            ));
        }
        let node = self.clone();
        let change = if action == DELETE {
            // Deletion must remain possible after a backend or pool loses capability.
            let snapshot = row.snapshots.get_mut(&name).ok_or_else(missing)?;
            snapshot.info.ready = false;
            let volumes = snapshot.volumes().collect();
            Change::from(VmOp::SnapshotDelete { vm, name, volumes })
        } else {
            if !row.definition.applied
                || row.definition.unchecked.is_some()
                || self.launch_on_host(vm).await? != Some(row.definition.launch)
            {
                return Err(conflict(
                    "the VM has pending changes or no launch, start and stop it first",
                ));
            }
            if row.definition.disks.is_empty()
                || row
                    .definition
                    .disks
                    .values()
                    .any(|disk| disk.made == Made::Attached || disk.size.is_none())
            {
                return Err(conflict("snapshots require VM-owned disks of known size"));
            }
            if !row.drop.is_empty() || row.is_over(self.deps.clock.now()) {
                return Err(conflict(
                    "finish pending cleanup or extend the VM's lifetime before taking or restoring a snapshot",
                ));
            }
            let mut space = row.definition.space_for_copy()?;
            if row.spec().firmware.kind == FirmwareKind::Uefi {
                space.entry(Name::default_storage()).or_default();
            }
            let nodes = self.deps.late.fleet()?.node_facts();
            for pool in space.keys() {
                let target = Target::storage(pool.clone(), self.deps.node.id, &nodes);
                permit.require_use(Privilege::StorageUse, &target)?;
            }
            let pools = self.deps.late.storage()?.pools(&self.itself()).await?;
            for pool in space.keys() {
                if !pools.iter().any(|p| {
                    &p.metadata.name == pool
                        && p.status.capabilities.contains(&StorageCapability::Snapshot)
                }) {
                    return Err(Problem::new(
                        ProblemCode::Unsupported,
                        format!("storage pool {pool} does not support local snapshots"),
                    ));
                }
            }
            if let Err(refusal) = self.check_pools(space.clone()).await? {
                return Err(Problem::new(ProblemCode::NoCapacity, refusal.reason));
            }
            if action == RESTORE {
                self.restore_snapshot(&mut row, name)?
            } else {
                self.create_snapshot(&mut row, name, space)?
            }
        };
        let part = if matches!(change.op, VmOp::SnapshotCreate { .. }) {
            let here = settings::Here::now(&self.deps)?;
            Some(
                self.part_of(&mut row.definition, &here.levels_of(&row.project))
                    .await?,
            )
        } else {
            None
        };
        let begun = self
            .begin(vm, Some(stored.version), move |current| {
                if part.is_some() {
                    node.hold_more(&mut node.state().ledger, &mut row, part.as_ref())?;
                }
                *current = row;
                Ok(change)
            })
            .await?;
        Ok(begun.operation)
    }

    fn create_snapshot(
        &self,
        row: &mut VmRow,
        name: Name,
        space: BTreeMap<Name, GiB>,
    ) -> Result<Change, Problem> {
        if row.snapshots.contains_key(&name) {
            return Err(conflict("that snapshot name is already in use"));
        }
        if row.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(conflict("delete a local snapshot before taking another"));
        }
        let vm = row.id;
        let definition = &row.definition;
        let abi = definition
            .abi
            .clone()
            .ok_or_else(|| conflict("the VM has no hardware pin"))?;
        let mut copies = Vec::new();
        let mut copy = |from, pool| {
            let id = self.new_volume();
            copies.push(SnapshotCopy {
                from,
                id,
                pool: PoolId(pool),
            });
            id
        };
        let mut disks = definition.disks.clone();
        for (key, disk) in &mut disks {
            disk.volume = copy(disk.volume, definition.spec.disks[key].storage.clone());
            disk.made = Made::ForTheVm;
        }
        let nvram = (definition.spec.firmware.kind == FirmwareKind::Uefi)
            .then(|| copy(definition.nvram, Name::default_storage()));
        let info = VmSnapshot {
            name: name.clone(),
            ready: false,
            created_at: self.deps.clock.now(),
            how: how_left(row),
            size: space.values().copied().fold(GiB(0), GiB::saturating_add),
            backend: abi.backend.clone(),
        };
        let snapshot = Snapshot {
            info,
            abi,
            identity: definition.identity.clone(),
            disks,
            nvram,
            default_pool: space
                .get(&Name::default_storage())
                .copied()
                .unwrap_or_default(),
        };
        row.snapshots.insert(name.clone(), snapshot);
        Ok(Change::from(VmOp::SnapshotCreate { vm, name, copies }))
    }

    fn restore_snapshot(&self, row: &mut VmRow, name: Name) -> Result<Change, Problem> {
        let snapshot = row.snapshots.get(&name).ok_or_else(missing)?;
        if !snapshot.info.ready {
            return Err(conflict("this snapshot is incomplete, retry its deletion"));
        }
        let before = Before::of(row);
        let next = &mut row.definition;
        if next.disks.keys().ne(snapshot.disks.keys())
            || snapshot.nvram.is_some() != (next.spec.firmware.kind == FirmwareKind::Uefi)
            || next.disks.iter().any(|(key, disk)| {
                let saved = &snapshot.disks[key];
                disk.size != saved.size || disk.base != saved.base
            })
        {
            return Err(conflict(
                "the snapshot requires the original disk layout, sizes, backing images and firmware",
            ));
        }
        // An earlier rollback can have rotated the generation ID without changing a single device.
        let mut original = next.clone();
        original.identity.vmgenid = snapshot.identity.vmgenid;
        if original.identity != snapshot.identity
            || self.check_hardware(row.id, &row.name, &original, Some(&snapshot.abi))?
                != snapshot.abi
        {
            return Err(conflict(
                "the snapshot requires the original backend and guest hardware",
            ));
        }
        let mut replace = |active: &mut VolumeId| {
            let id = std::mem::replace(active, self.new_volume());
            row.drop.push(OwnVolume { id, keep: false });
        };
        for (key, disk) in &mut next.disks {
            replace(&mut disk.volume);
            disk.made = Made::CopiedFrom(snapshot.disks[key].volume);
        }
        if let Some(efi) = snapshot.nvram {
            replace(&mut next.nvram);
            next.nvram_from = Some(efi);
        }
        next.identity = next.identity.clone().back_in_time(&mut rand::rng());
        next.runtime = self.platform.runtime;
        next.applied = false;
        next.abi = Some(self.check_hardware(row.id, &row.name, next, next.abi.as_ref())?);
        row.inherited = Some(Inherited {
            how: snapshot.info.how,
            after: row.last_run,
        });
        row.definition.launch = row.next_launch();
        let define = Define {
            undo: true,
            drop: row.to_drop(),
            ..row.definition.since(Some(&before.definition))
        };
        Ok(Change {
            before: Some(before),
            ..Change::from(VmOp::SnapshotRestore {
                vm: row.id,
                name,
                define,
            })
        })
    }
}
