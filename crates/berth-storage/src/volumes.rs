//! Volumes that live longer than a VM.

use std::os::unix::fs::MetadataExt;

use berth_api::{
    Applied, EventAction, Kind, Problem, PutRequest, Vm, Volume, VolumeSpec, VolumeStatus,
};
use berth_auth::{OwnerChain, Permit, Target};
use berth_privd_proto::{PoolId, VolumeOp};
use berth_service::{
    About, Growth, KeptVolume, VolumeBase, WriteOptions,
    projects::{check_project, project_named},
};
use berth_spec::{DiskSource, GuestIdentity, code};
use berth_store::{Expect, Record, StoreError, Tx, Versioned};
use berth_types::{
    Generation, GiB, ImageFormat, Labels, Name, Sha256, UniqueName, VmId, VolumeId, VolumeRef,
};
use serde::{Deserialize, Serialize};

use crate::{
    conflict, internal, invalid,
    objects::{self, Meta, Object, WithMeta},
    service::Storage,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeRow {
    pub id: VolumeId,
    pub project: UniqueName,
    pub name: Name,
    pub meta: Meta,
    pub spec: VolumeSpec,
    /// False between the record and the file, so a crash there can be made good.
    pub made: bool,
    kept: Option<Kept>,
    /// Of the VM that ran the system on the volume last.
    #[serde(default)]
    identity: Option<GuestIdentity>,
}

/// What a disk brings along from the VM that it was made with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kept {
    /// Absent once that VM has given it up.
    vm: Option<VmId>,
    /// The digest and the format of the image under the disk.
    base: Option<(Sha256, ImageFormat)>,
    chain: OwnerChain,
}

/// A volume whose file is as large as somebody asked for.
#[derive(Clone, Copy)]
struct Grown {
    volume: VolumeId,
    is_larger: bool,
}

impl Record for VolumeRow {
    const KIND: &'static str = "volume";
    const SCHEMA: u16 = 2;

    fn key(&self) -> String {
        key(&self.project, &self.name)
    }
}

fn key(project: &UniqueName, name: &Name) -> String {
    format!("{project}/{}/{name}", project.id)
}

fn key_of(permit: &Permit) -> Result<String, Problem> {
    match (permit.volume_ref()?, permit.target().its_project()) {
        (VolumeRef::Name(name), Some(project)) => Ok(key(&project, name)),
        // Resolving the target found nothing.
        _ => Err(objects::missing(Kind::Volume)),
    }
}

impl Object for VolumeRow {
    const API_KIND: Kind = Kind::Volume;

    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn name(&self) -> &Name {
        &self.name
    }

    fn id(&self) -> String {
        self.id.to_string()
    }

    fn project(&self) -> Option<&UniqueName> {
        Some(&self.project)
    }
}

impl WithMeta for VolumeRow {
    fn with_meta(self, meta: Meta) -> Self {
        Self { meta, ..self }
    }
}

impl VolumeRow {
    fn attached_to(&self, vms: &[Vm]) -> Option<VmId> {
        // That VM may still run, and its spec does not name the volume.
        let first = self.kept.as_ref().and_then(|kept| kept.vm);
        if first.is_some() && vms.iter().any(|vm| vm.metadata.id.parse().ok() == first) {
            return first;
        }
        let uses = |vm: &&Vm| {
            let mut disks = vm.spec.disks.values();
            vm.metadata.project_id == Some(self.project.id)
                && disks.any(|disk| disk.source == DiskSource::Volume(self.name.clone()))
        };
        vms.iter().find(uses)?.metadata.id.parse().ok()
    }
}

impl Storage {
    async fn volume_rows(&self) -> Result<Vec<Versioned<VolumeRow>>, Problem> {
        Ok(self.deps.store.read(|tx| tx.list::<VolumeRow>()).await?)
    }

    fn volume_view(&self, stored: &Versioned<VolumeRow>, vms: &[Vm]) -> Volume {
        let row = &stored.record;
        let path = PoolId(row.spec.storage.clone());
        let path = self.deps.host.paths().volume(&path, &row.id);
        // In system mode berthd may not look into the directory of the volumes, so it can only say
        // how large the volume may become.
        let allocated = match path.metadata() {
            Ok(file) => file.blocks() * 512,
            Err(_) => row.spec.size.checked_bytes().unwrap_or(u64::MAX),
        };
        let status = VolumeStatus {
            id: row.id,
            node: self.deps.node.id,
            attached_to: row.attached_to(vms),
            allocated,
        };
        objects::resource(stored, row.spec.clone(), status)
    }

    /// Always by name, so that a rule about the name also holds for a request by id.
    pub async fn volume_target(
        &self,
        volume: &VolumeRef,
        project: &Name,
    ) -> Result<Target, Problem> {
        let me = self.deps.node.id;
        let policy = self.world.policy()?;
        let mut rows = self.volume_rows().await?.into_iter().map(|row| row.record);
        let row = rows.find(|row| match volume {
            VolumeRef::Id(id) => row.id == *id,
            VolumeRef::Name(name) => row.name == *name && policy.is_in(&row.project, project),
        });
        Ok(match row {
            Some(row) => {
                let mut target = Target::volume(VolumeRef::Name(row.name), me, row.project);
                target.managed_by = row.meta.managed_by;
                target.chain = row.kept.map(|kept| kept.chain);
                target
            }
            None => Target::new_volume(volume.clone(), me, project.clone()),
        })
    }

    pub async fn volumes(&self) -> Result<Vec<Volume>, Problem> {
        let (rows, vms) = (self.volume_rows().await?, self.vms().await?);
        Ok(rows.iter().map(|row| self.volume_view(row, &vms)).collect())
    }

    pub async fn volume(&self, permit: &Permit) -> Result<Volume, Problem> {
        let row = objects::get(&self.deps.store, key_of(permit)?).await?;
        Ok(self.volume_view(&row, &self.vms().await?))
    }

    pub async fn put_volume(
        &self,
        permit: &Permit,
        put: PutRequest<VolumeSpec>,
        options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        let VolumeRef::Name(name) = permit.volume_ref()?.clone() else {
            return Err(objects::missing(Kind::Volume));
        };
        if !options.release {
            self.known_pool(&put.spec.storage).await?;
        }
        let vms = self.vms().await?;
        let in_project = permit.project_name()?;
        let policy = self.world.policy_about(in_project).await?;
        let project = match permit.target().its_project() {
            Some(project) => project,
            None => project_named(&policy, in_project)?,
        };

        let dry_run = options.dry_run;
        let now = self.now();
        let new = VolumeId::new(now, rand::random());
        let (key, write) = (key(&project, &name), options.clone());
        let turn = self.volumes.take(key.clone()).await;
        let grown = self.grow(key.clone(), &put.spec, &options).await?;
        let mut options = options;
        if grown.is_some() {
            // It is compared already, and the VM of the volume may have written the new size down.
            options.if_match = None;
        }
        let applied = objects::put(&self.deps.store, key, options, now, move |tx, current| {
            let current: Option<&VolumeRow> = current;
            if current.is_none() {
                check_project(tx, &policy, &project, now)?;
            }
            let same = match current {
                Some(current) if current.spec.storage != put.spec.storage => {
                    let message = "a volume cannot move to another storage pool yet";
                    return Err(invalid("storage", code::UNSUPPORTED, message).into());
                }
                Some(current) if current.spec.size > put.spec.size => {
                    let size = current.spec.size;
                    let message =
                        format!("the volume has {size} GiB, and nothing makes a volume smaller");
                    return Err(invalid("size", code::CONFLICT, message).into());
                }
                // Somebody else made it since this request looked.
                Some(current)
                    if current.spec != put.spec
                        && grown.is_none_or(|grown| grown.volume != current.id) =>
                {
                    return Err(StoreError::Stale);
                }
                current => current.is_some_and(|current| current.spec == put.spec),
            };
            let meta = current.map(|current| &current.meta);
            Ok(VolumeRow {
                id: current.map_or(new, |current| current.id),
                made: current.is_some_and(|current| current.made),
                kept: current.and_then(|current| current.kept.clone()),
                identity: current.and_then(|current| current.identity.clone()),
                meta: Meta::next(meta, put.labels, same, &write, now),
                project,
                name,
                spec: put.spec,
            })
        });
        let Applied {
            changed,
            mut object,
        } = applied.await?;
        drop(turn);
        if !dry_run && !object.record.made {
            object = self.make_volume(object.record.key()).await?;
        }
        Ok(Applied {
            changed: changed || grown.is_some_and(|grown| grown.is_larger),
            object: self.volume_view(&object, &vms),
        })
    }

    /// Makes the file of a volume as large as `spec` says, if that is larger than it was, before
    /// anybody writes down that it is. The caller has the turn. `None` if the volume cannot have the new
    /// size.
    async fn grow(
        &self,
        key: String,
        spec: &VolumeSpec,
        options: &WriteOptions,
    ) -> Result<Option<Grown>, Problem> {
        let stored: Option<Versioned<VolumeRow>> = objects::find(&self.deps.store, key).await?;
        let Some(stored) = stored.filter(|_| !options.release) else {
            return Ok(None);
        };
        objects::check(Some(&stored), options)?;
        let row = &stored.record;
        let is_larger = row.spec.size < spec.size;
        let grown = Grown {
            volume: row.id,
            is_larger,
        };
        if !row.made {
            // Its file gets the size that the record has by then.
            return Ok(Some(grown));
        }
        if row.spec.storage != spec.storage || row.spec.size > spec.size {
            return Ok(None);
        }
        let (id, size) = (row.id, spec.size);
        let growth = Growth {
            volume: id,
            size,
            is_on_image: row.kept.as_ref().is_some_and(|kept| kept.base.is_some()),
        };
        if is_larger || row.attached_to(&self.vms().await?).is_some() {
            self.world.grow_volume(growth, options.dry_run).await?;
        }
        if is_larger && !options.dry_run {
            self.ask(VolumeOp::Grow { id, size }).await?;
        }
        Ok(Some(grown))
    }

    /// Makes the file of a new volume. If the host refuses, there is no volume.
    async fn make_volume(&self, key: String) -> Result<Versioned<VolumeRow>, Problem> {
        let _turn = self.volumes.take(key.clone()).await;
        let stored: Option<Versioned<VolumeRow>> =
            objects::find(&self.deps.store, key.clone()).await?;
        let Some(stored) = stored else {
            return Err(conflict("the volume was given up in the meantime"));
        };
        if stored.record.made {
            return Ok(stored);
        }
        let row = &stored.record;
        let (id, pool, size) = (row.id, PoolId(row.spec.storage.clone()), row.spec.size);
        let vm = None;
        if let Err(problem) = self.ask(VolumeOp::CreateBlank { id, vm, pool, size }).await {
            self.give_up(stored).await;
            return Err(problem);
        }
        let made = self.deps.store.write(move |tx| {
            let Versioned { version, record } = tx.get(&key)?.ok_or(StoreError::Missing)?;
            let record = VolumeRow {
                made: true,
                ..record
            };
            let version = tx.put(&record, Expect::Version(version))?;
            Ok(Versioned { version, record })
        });
        Ok(made.await?)
    }

    /// The host may have made the file although its answer was lost, so the volume stays on record
    /// until there surely is none. The caller has the turn.
    async fn give_up(&self, stored: Versioned<VolumeRow>) {
        let (id, name) = (stored.record.id, stored.record.name.clone());
        let forgotten = match self.ask_to_remove(VolumeOp::Remove { id }).await {
            Ok(()) => objects::delete(&self.deps.store, stored, self.now()).await,
            refused => refused,
        };
        if let Err(problem) = forgotten {
            tracing::warn!(volume = %name, %problem, "an unfinished volume stays on record");
        }
    }

    pub fn keep_volume(&self, tx: &mut Tx<'_>, volume: KeptVolume) -> Result<(), StoreError> {
        let now = self.now();
        let mut rows = tx.list::<VolumeRow>()?.into_iter().map(|row| row.record);
        if rows.any(|row| row.id == volume.id) {
            return Ok(());
        }
        let taken = tx.get::<VolumeRow>(&key(&volume.project, &volume.name))?;
        let name = match taken {
            None => volume.name,
            Some(_) => format!("disk-{}", volume.id)
                .parse()
                .map_err(|_| internal("the id of a volume is not a name"))?,
        };
        let row = VolumeRow {
            id: volume.id,
            project: volume.project,
            name,
            meta: Meta {
                labels: Labels::default(),
                generation: Generation(1),
                managed_by: None,
                created_at: now,
            },
            spec: VolumeSpec {
                size: volume.size,
                storage: volume.storage,
            },
            made: true,
            kept: Some(Kept {
                vm: Some(volume.vm),
                base: volume.base.map(|base| (base.digest, base.format)),
                chain: volume.chain,
            }),
            identity: volume.identity,
        };
        tx.put(&row, Expect::Absent)?;
        tx.append_event(objects::event(&row, EventAction::Created, now))?;
        Ok(())
    }

    pub fn let_go(tx: &mut Tx<'_>, volume: VolumeId) -> Result<(), StoreError> {
        let mut rows = tx.list::<VolumeRow>()?.into_iter();
        let row = rows.find(|row| row.record.id == volume);
        let Some(Versioned {
            mut record,
            version,
        }) = row
        else {
            return Ok(());
        };
        if let Some(kept) = record.kept.as_mut().filter(|kept| kept.vm.is_some()) {
            kept.vm = None;
            tx.put(&record, Expect::Version(version))?;
        }
        Ok(())
    }

    pub fn remember(
        tx: &mut Tx<'_>,
        volume: VolumeId,
        identity: GuestIdentity,
    ) -> Result<(), StoreError> {
        // A deletion waits for this, and the damaged record of another volume must not stop it.
        let (rows, _) = tx.list_readable::<VolumeRow>()?;
        let Some(stored) = rows.into_iter().find(|row| row.record.id == volume) else {
            return Ok(());
        };
        let identity = Some(identity);
        if stored.record.identity != identity {
            let row = VolumeRow {
                identity,
                ..stored.record
            };
            tx.put(&row, Expect::Version(stored.version))?;
        }
        Ok(())
    }

    pub async fn remembered(&self, volume: VolumeId) -> Result<Option<GuestIdentity>, Problem> {
        let (rows, _) = (self.deps.store)
            .read(|tx| tx.list_readable::<VolumeRow>())
            .await?;
        let mut rows = rows.into_iter().map(|row| row.record);
        Ok(rows
            .find(|row| row.id == volume)
            .and_then(|row| row.identity))
    }

    pub fn has_grown(
        &self,
        tx: &mut Tx<'_>,
        volume: VolumeId,
        size: GiB,
    ) -> Result<(), StoreError> {
        let mut rows = tx.list::<VolumeRow>()?.into_iter();
        let grown = rows.find(|row| row.record.id == volume && row.record.spec.size < size);
        let Some(Versioned { version, record }) = grown else {
            return Ok(());
        };
        let row = VolumeRow {
            spec: VolumeSpec {
                size,
                ..record.spec
            },
            meta: Meta {
                generation: Generation(record.meta.generation.0 + 1),
                ..record.meta
            },
            ..record
        };
        tx.put(&row, Expect::Version(version))?;
        tx.append_event(objects::event(&row, EventAction::Updated, self.now()))?;
        Ok(())
    }

    /// The disks that need this content although no VM may use them.
    pub async fn volumes_on(&self, digest: &Sha256) -> Result<Vec<Name>, Problem> {
        let rows = self.volume_rows().await?.into_iter().map(|row| row.record);
        let needs = |row: &VolumeRow| {
            let base = row.kept.as_ref().and_then(|kept| kept.base.as_ref());
            base.is_some_and(|(base, _)| base == digest)
        };
        Ok(rows.filter(needs).map(|row| row.name).collect())
    }

    pub async fn volume_base(&self, volume: VolumeId) -> Result<Option<VolumeBase>, Problem> {
        let mut rows = self.volume_rows().await?.into_iter().map(|row| row.record);
        let kept = rows.find(|row| row.id == volume).and_then(|row| row.kept);
        let base = kept.and_then(|kept| kept.base);
        Ok(base.map(|(digest, format)| VolumeBase { digest, format }))
    }

    pub async fn resume_volumes(&self) -> Result<(), Problem> {
        for row in self.volume_rows().await? {
            if row.record.made {
                continue;
            }
            let name = row.record.name.clone();
            if let Err(problem) = self.make_volume(row.record.key()).await {
                tracing::warn!(volume = %name, %problem, "a volume could not be made");
            }
        }
        Ok(())
    }

    pub async fn delete_volume(
        &self,
        permit: &Permit,
        options: WriteOptions,
    ) -> Result<(), Problem> {
        let key = key_of(permit)?;
        // Its file may just be made.
        let _turn = self.volumes.take(key.clone()).await;
        let row = objects::get::<VolumeRow>(&self.deps.store, key).await?;
        objects::check(Some(&row), &options)?;
        if let Some(vm) = row.record.attached_to(&self.all_vms().await?) {
            let detail = format!("the volume is attached to VM {vm}");
            let hint =
                "a VM that does not name it any more lets go of it when it starts or changes";
            return Err(conflict(detail).with_hint(hint));
        }
        if options.dry_run {
            return Ok(());
        }
        let id = row.record.id;
        self.ask_to_remove(VolumeOp::Remove { id }).await?;
        objects::delete(&self.deps.store, row, self.now()).await
    }
}
