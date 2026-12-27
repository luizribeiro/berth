//! What a VM may have at most. Only its node knows how large all of its disks are.

use std::collections::BTreeMap;

use roost_api::{Condition, Problem};
use roost_service::settings;
use roost_spec::{
    CompleteSpec, FieldError, Level, Share, ShareLimit, VmSize, code, grown_over_limit, limits_of,
    over_limit, strictest,
};
use roost_types::{GiB, MiB, Name, SettingOrigin, Sha256};

use crate::{
    Node,
    records::{Definition, DiskRow, RunningAs, VmRow},
};

/// What a VM has of the share of its project, and the most that this share can be.
#[derive(Clone, Copy, Debug)]
pub struct PartOf {
    pub share: Share,
    pub most: ShareLimit,
}

/// Any limit that needs the size of every disk: whose it is, how much it allows, and for what.
fn disk_limit(levels: &[Level<'_>]) -> Option<(SettingOrigin, GiB, &'static str)> {
    let of_vm = strictest(levels, |limits| limits.disk_gib);
    let of_vm = of_vm.map(|(by, most)| (by, most, "one VM"));
    let of_all = ShareLimit::of(levels).disk();
    of_vm.or(of_all.map(|(by, most)| (by, most, "all VMs of a project on one node")))
}

/// A disk that nobody knows the size of counts as nothing.
fn size_of(
    spec: &CompleteSpec,
    disks: &BTreeMap<Name, DiskRow>,
    images: &BTreeMap<Sha256, GiB>,
) -> VmSize {
    let disks = disks.values();
    let disks = disks.filter_map(|disk| disk_size(disk, images));
    let disks = disks.fold(GiB(0), GiB::saturating_add);
    VmSize {
        // Was compared when the VM was made. It stays in the guest, and in the copies of its disk.
        agent: None,
        ..VmSize::of(spec, Some(disks))
    }
}

/// What counts for the project of a VM. One that runs with less or more than its next start gives it
/// needs room for both.
pub fn share_of(definition: &Definition, running: Option<&RunningAs>) -> Share {
    let of = |spec, disks| Share::from(&size_of(spec, disks, &BTreeMap::new()));
    let next = of(&definition.spec, &definition.disks);
    running.map_or(next, |running| {
        next.or_larger(of(&running.spec, &running.disks))
    })
}

/// `None` for a disk that is as large as an image which is not here yet.
fn disk_size(disk: &DiskRow, images: &BTreeMap<Sha256, GiB>) -> Option<GiB> {
    let image = || images.get(&disk.image_digest()?).copied();
    disk.size.or_else(image)
}

impl Node {
    /// What all VMs of this node together can really use, however often it is given out.
    pub fn memory_for_vms(&self) -> Result<MiB, Problem> {
        let settings = self.deps.late.fleet()?.own_settings();
        Ok(self.platform.memory_for_vms(&settings.capacity))
    }

    /// How large the images are that this node has.
    pub async fn image_sizes(&self) -> Result<BTreeMap<Sha256, GiB>, Problem> {
        let images = self.deps.late.storage()?.images(&self.itself()).await?;
        let known = images.iter().filter(|image| image.status.virtual_size > 0);
        Ok(known
            .map(|image| {
                let size = GiB(image.status.virtual_size.div_ceil(1 << 30));
                (image.spec.sha256, size)
            })
            .collect())
    }

    /// Everything of a definition that is more than a limit allows. For a VM that had another one
    /// `before`, only what grew.
    pub async fn over_limit(
        &self,
        before: Option<&Definition>,
        after: &Definition,
        levels: &[Level<'_>],
    ) -> Result<Vec<FieldError>, Problem> {
        let limit = disk_limit(levels);
        let images = self.sizes_for(after, levels).await?;
        let size = |of: &Definition| size_of(&of.spec, &of.disks, &images);
        let mut errors = grown_over_limit(before.map(size).as_ref(), &size(after), levels);
        let (memory, most) = (after.spec.memory(), self.memory_for_vms()?);
        if memory > most && before.is_none_or(|before| memory > before.spec.memory()) {
            errors.push(FieldError {
                path: "memory.mib".to_owned(),
                code: code::OVER_LIMIT.to_owned(),
                message: format!("this node has {most} MiB for VMs, and one VM gets no more"),
            });
        }
        let Some((by, most, of)) = limit else {
            return Ok(errors);
        };
        for (name, disk) in &after.disks {
            let is_new = before.is_none_or(|before| !before.disks.contains_key(name));
            if is_new && disk_size(disk, &images).is_none() {
                errors.push(FieldError {
                    path: format!("disks.{name}.size"),
                    code: code::REQUIRED.to_owned(),
                    message: format!(
                        "{} allow at most {most} GiB for the disks of {of} together, and this node \
                         does not know how large the image is; say it here",
                        limits_of(by)
                    ),
                });
            }
        }
        Ok(errors)
    }

    /// The images whose size counts for a limit and is not in the definition yet.
    async fn sizes_for(
        &self,
        definition: &Definition,
        levels: &[Level<'_>],
    ) -> Result<BTreeMap<Sha256, GiB>, Problem> {
        let is_open = definition.disks.values().any(|disk| disk.size.is_none());
        if is_open && disk_limit(levels).is_some() {
            return self.image_sizes().await;
        }
        Ok(BTreeMap::new())
    }

    /// What a VM is to have of what its project may have on this node.
    pub async fn part_of(
        &self,
        definition: &mut Definition,
        levels: &[Level<'_>],
    ) -> Result<PartOf, Problem> {
        // The ledger can be told from the record what the VM holds before anybody has made the disks,
        // and a limit can come in that time.
        if definition.disks.values().any(|disk| disk.size.is_none()) {
            let images = self.image_sizes().await?;
            for disk in definition.disks.values_mut() {
                disk.size = disk_size(disk, &images);
            }
        }
        Ok(PartOf {
            share: share_of(definition, None),
            most: ShareLimit::of(levels),
        })
    }

    /// Says that a VM has more than it could get today. It keeps that, also when it starts again.
    pub fn over_limit_now(&self, row: &VmRow) -> Result<Option<Condition>, Problem> {
        let here = settings::Here::now(&self.deps)?;
        let definition = &row.definition;
        let size = size_of(&definition.spec, &definition.disks, &BTreeMap::new());
        let over = over_limit(&size, &here.levels_of(&row.project));
        if over.is_empty() {
            return Ok(None);
        }
        let over: Vec<_> = over.iter().map(ToString::to_string).collect();
        let policy = here.roster.policy();
        // Nobody notes when the VM went over the limit. This is the latest that it can have been.
        let since = match policy.fleet_settings() {
            Some(fleet)
                if !over_limit(&size, &settings::levels_of(policy, &row.project)).is_empty() =>
            {
                fleet.updated_at
            }
            // The file of the node was read then.
            _ => self.platform.since,
        };
        Ok(Some(Condition {
            kind: "overLimit".into(),
            ok: false,
            message: format!(
                "the VM keeps what it has and cannot get more: {}",
                over.join("; ")
            ),
            since: since.max(row.created_at),
        }))
    }
}
