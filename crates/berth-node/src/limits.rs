//! What a VM may have at most. Only its node knows how large all of its disks are.

use std::collections::BTreeMap;

use berth_api::{Condition, Problem};
use berth_service::settings;
use berth_spec::{
    FieldError, Level, VmSize, code, grown_over_limit, limits_of, over_limit, strictest,
};
use berth_types::{GiB, MiB, Sha256};

use crate::{
    Node,
    records::{Definition, DiskRow, VmRow},
};

/// A disk that nobody knows the size of counts as nothing.
fn size_of(definition: &Definition, images: &BTreeMap<Sha256, GiB>) -> VmSize {
    let disks = definition.disks.values();
    let disks = disks.filter_map(|disk| disk_size(disk, images));
    let disks = disks.fold(GiB(0), GiB::saturating_add);
    VmSize {
        // Was compared when the VM was made. It stays in the guest, and in the copies of its disk.
        agent: None,
        ..VmSize::of(&definition.spec, Some(disks))
    }
}

/// `None` for a disk that is as large as an image which is not here yet.
fn disk_size(disk: &DiskRow, images: &BTreeMap<Sha256, GiB>) -> Option<GiB> {
    let image = || images.get(&disk.base?.digest).copied();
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
        let limit = strictest(levels, |limits| limits.disk_gib);
        let is_open = after.disks.values().any(|disk| disk.size.is_none());
        let images = match limit {
            Some(_) if is_open => self.image_sizes().await?,
            _ => BTreeMap::new(),
        };
        let before_size = before.map(|before| size_of(before, &images));
        let mut errors = grown_over_limit(before_size.as_ref(), &size_of(after, &images), levels);
        let (memory, most) = (after.spec.memory(), self.memory_for_vms()?);
        if memory > most && before.is_none_or(|before| memory > before.spec.memory()) {
            errors.push(FieldError {
                path: "memory.mib".to_owned(),
                code: code::OVER_LIMIT.to_owned(),
                message: format!("this node has {most} MiB for VMs, and one VM gets no more"),
            });
        }
        let Some((by, most)) = limit else {
            return Ok(errors);
        };
        for (name, disk) in &after.disks {
            let is_new = before.is_none_or(|before| !before.disks.contains_key(name));
            if is_new && disk_size(disk, &images).is_none() {
                errors.push(FieldError {
                    path: format!("disks.{name}.size"),
                    code: code::REQUIRED.to_owned(),
                    message: format!(
                        "{} allow at most {most} GiB for the disks of one VM together, and this \
                         node does not know how large the image is; say it here",
                        limits_of(by)
                    ),
                });
            }
        }
        Ok(errors)
    }

    /// Says that a VM has more than it could get today. It keeps that, also when it starts again.
    pub fn over_limit_now(&self, row: &VmRow) -> Result<Option<Condition>, Problem> {
        let here = settings::Here::now(&self.deps)?;
        let size = size_of(&row.definition, &BTreeMap::new());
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
