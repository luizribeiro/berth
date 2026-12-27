//! Storage pools: directories for volumes and images.

use std::collections::{BTreeMap, BTreeSet};

use berth_api::{
    Applied, Kind, Problem, PutRequest, StoragePool, StoragePoolSpec, StoragePoolStatus,
};
use berth_auth::{Permit, Target};
use berth_ops::host_problem;
use berth_privd_proto::{HostReply, PoolId, RefusalKind, StorageRequest, VolumeOp, VolumeReply};
use berth_service::{About, WriteOptions};
use berth_spec::code;
use berth_store::{Record, Versioned};
use berth_types::{Generation, Labels, Name, StorageCapability, UnixMillis};
use serde::{Deserialize, Serialize};

use crate::{
    conflict,
    images::{ContentRow, ImageRow},
    internal, invalid,
    objects::{self, Meta, Object, WithMeta},
    service::Storage,
    volumes::VolumeRow,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolRow {
    pub name: Name,
    pub meta: Meta,
    pub spec: StoragePoolSpec,
}

impl Record for PoolRow {
    const KIND: &'static str = "storage-pool";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        self.name.to_string()
    }
}

impl Object for PoolRow {
    const API_KIND: Kind = Kind::StoragePool;

    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn name(&self) -> &Name {
        &self.name
    }

    /// Every node has the default pool, also before anybody configures it.
    fn built_in(key: &str) -> Option<Self> {
        let name = Name::default_storage();
        (key == name.as_str()).then(|| Self {
            name,
            meta: Meta {
                labels: Labels::default(),
                generation: Generation(1),
                managed_by: None,
                created_at: UnixMillis(0),
            },
            spec: StoragePoolSpec::default(),
        })
    }
}

impl WithMeta for PoolRow {
    fn with_meta(self, meta: Meta) -> Self {
        Self { meta, ..self }
    }
}

impl Storage {
    async fn pool_rows(&self) -> Result<Vec<Versioned<PoolRow>>, Problem> {
        let mut rows = self.deps.store.read(|tx| tx.list::<PoolRow>()).await?;
        let default = Name::default_storage();
        if !rows.iter().any(|row| row.record.name == default) {
            let default = objects::built_in(default.as_str());
            rows.splice(..0, default);
        }
        Ok(rows)
    }

    async fn find_pool(&self, name: &Name) -> Result<Option<Versioned<PoolRow>>, Problem> {
        objects::find(&self.deps.store, name.to_string()).await
    }

    async fn pool_row(&self, name: &Name) -> Result<Versioned<PoolRow>, Problem> {
        objects::get(&self.deps.store, name.to_string()).await
    }

    /// Checks a pool that the spec of another object names.
    pub async fn known_pool(&self, name: &Name) -> Result<PoolId, Problem> {
        if self.find_pool(name).await?.is_none() {
            let message = format!("there is no storage pool {name}");
            return Err(invalid("storage", code::INVALID, message));
        }
        Ok(PoolId(name.clone()))
    }

    async fn pool_view(&self, stored: &Versioned<PoolRow>) -> Result<StoragePool, Problem> {
        let pool = PoolId(stored.record.name.clone());
        let mut status = self.unknown_status();
        match self.ask(VolumeOp::Usage { pool }).await {
            Ok(HostReply::Volume(VolumeReply::Usage { total, used, free })) => {
                (status.total, status.used, status.free) = (total, used, free);
                use StorageCapability::{
                    Convert, Copy, Export, Grow, ImportQcow2, ImportRaw, Materialize, Overlay, Raw,
                };
                status.capabilities = [Raw, Copy, Grow, Export, StorageCapability::Snapshot].into();
                let images = [Overlay, ImportRaw, ImportQcow2, Materialize, Convert];
                match self.inspector.check_available() {
                    Ok(()) => status.capabilities.extend(images),
                    Err(problem) => {
                        for cap in images {
                            status
                                .lacking
                                .insert(cap.to_string(), problem.detail.clone());
                        }
                    }
                }
            }
            Ok(_) => return Err(internal("the host answered another question")),
            // One that cannot be read, such as a broken disk, hides no other pool.
            Err(problem) => status.problem = Some(problem.detail),
        }
        Ok(objects::resource(
            stored,
            stored.record.spec.clone(),
            status,
        ))
    }

    fn unknown_status(&self) -> StoragePoolStatus {
        StoragePoolStatus {
            node: self.deps.node.id,
            capabilities: BTreeSet::new(),
            lacking: BTreeMap::new(),
            total: 0,
            used: 0,
            free: 0,
            problem: None,
        }
    }

    pub async fn pool_target(&self, pool: &Name) -> Result<Target, Problem> {
        let mut target = self.world.pool_target(pool.clone())?;
        if let Some(row) = self.find_pool(pool).await? {
            target.managed_by = row.record.meta.managed_by;
        }
        Ok(target)
    }

    pub async fn pools(&self) -> Result<Vec<StoragePool>, Problem> {
        let mut pools = Vec::new();
        for row in self.pool_rows().await? {
            pools.push(self.pool_view(&row).await?);
        }
        Ok(pools)
    }

    pub async fn pool(&self, permit: &Permit) -> Result<StoragePool, Problem> {
        self.pool_view(&self.pool_row(permit.storage_name()?).await?)
            .await
    }

    pub async fn put_pool(
        &self,
        permit: &Permit,
        put: PutRequest<StoragePoolSpec>,
        options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        let name = permit.storage_name()?.clone();
        let current = self.find_pool(&name).await?;
        objects::check(current.as_ref(), &options)?;
        if !options.release {
            match &current {
                Some(current) if current.record.spec != put.spec => {
                    let message = "a storage pool cannot move";
                    return Err(invalid("path", code::UNSUPPORTED, message));
                }
                None => self.make_pool(&name, &put.spec, options.dry_run).await?,
                Some(_) => {}
            }
        }

        // A dry run makes no directory that could be measured.
        let unmade = options.dry_run && current.is_none();
        let now = self.now();
        let key = name.to_string();
        let write = options.clone();
        let applied = objects::put(&self.deps.store, key, options, now, move |_, current| {
            let current: Option<&PoolRow> = current;
            let same = current.is_some_and(|current| current.spec == put.spec);
            let meta = current.map(|current| &current.meta);
            Ok(PoolRow {
                meta: Meta::next(meta, put.labels, same, &write, now),
                name,
                spec: put.spec,
            })
        });
        let Applied { changed, object } = applied.await?;
        let object = if !unmade {
            self.pool_view(&object).await?
        } else {
            let status = self.unknown_status();
            objects::resource(&object, object.record.spec.clone(), status)
        };
        Ok(Applied { changed, object })
    }

    async fn make_pool(
        &self,
        name: &Name,
        spec: &StoragePoolSpec,
        dry_run: bool,
    ) -> Result<(), Problem> {
        let pool = PoolId(name.clone());
        let path = spec.path.clone();
        let request = if dry_run {
            StorageRequest::CheckPool { pool, path }
        } else {
            StorageRequest::PutPool { pool, path }
        };
        match self.deps.host.call(request.into()).await {
            Ok(_) => Ok(()),
            // Only the host knows its storage roots.
            Err(refusal) if refusal.kind == RefusalKind::Invalid => {
                Err(invalid("path", code::INVALID, refusal.message))
            }
            Err(refusal) => Err(host_problem(refusal)),
        }
    }

    pub async fn delete_pool(&self, permit: &Permit, options: WriteOptions) -> Result<(), Problem> {
        let name = permit.storage_name()?;
        let row = self.pool_row(name).await?;
        objects::check(Some(&row), &options)?;
        if *name == Name::default_storage() {
            return Err(conflict("every node keeps its default storage pool"));
        }
        let users = self.pool_users(name).await?;
        if !users.is_empty() {
            let users = users.into_iter().collect::<Vec<_>>().join(", ");
            return Err(conflict(format!("the storage pool is used by {users}")));
        }
        if options.dry_run {
            return Ok(());
        }
        let pool = PoolId(name.clone());
        self.ask_to_remove(StorageRequest::DropPool { pool })
            .await?;
        objects::delete(&self.deps.store, row, self.now()).await
    }

    async fn pool_users(&self, pool: &Name) -> Result<BTreeSet<String>, Problem> {
        let wanted = pool.clone();
        let users = self.deps.store.read(move |tx| {
            let volumes = tx.list::<VolumeRow>()?.into_iter().map(|row| row.record);
            let volumes = volumes.filter(|volume| volume.spec.storage == wanted);
            let mut users: BTreeSet<_> = volumes
                .map(|volume| format!("volume {}", volume.name))
                .collect();
            let contents = tx.list::<ContentRow>()?.into_iter().map(|row| row.record);
            // Content stays where it was first added, whatever its names say.
            let mut here: BTreeMap<_, _> = contents
                .filter(|content| content.pool == wanted)
                .map(|content| (content.digest, false))
                .collect();
            for image in tx.list::<ImageRow>()?.into_iter().map(|row| row.record) {
                let named = here.get_mut(&image.spec.sha256).map(|named| *named = true);
                if named.is_some() || image.spec.storage == wanted {
                    users.insert(format!("image {}", image.name));
                }
            }
            let nameless = here.into_iter().filter(|(_, named)| !named);
            users.extend(nameless.map(|(digest, _)| format!("the content {digest}")));
            Ok(users)
        });
        let mut users = users.await?;
        for vm in self.all_vms().await? {
            if vm.spec.disks.values().any(|disk| disk.storage == *pool) {
                users.insert(format!("VM {}", vm.metadata.name));
            }
        }
        Ok(users)
    }
}
