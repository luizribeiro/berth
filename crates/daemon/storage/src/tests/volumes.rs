use std::collections::BTreeMap;

use berth_api::{
    Applied, AskProject, ProjectStep, StoragePool, StoragePoolSpec, Volume, VolumeSpec,
};
use berth_service::projects::{ProjectsAfterJoin, close_project};
use berth_store::{Expect, Record, Tx};
use berth_types::{GiB, StorageCapability, VolumeId, VolumeRef};

use super::*;

impl Fixture {
    async fn volume_permit(&self, op: &'static str, volume: &str) -> Permit {
        let volume: VolumeRef = volume.parse().unwrap();
        let target = self.service.volume_target(&volume, &name("lab")).await;
        permit(0, op, &target.unwrap())
    }

    async fn put_volume(&self, volume: &str, size: u64) -> Result<Volume, Problem> {
        self.put_volume_in("default", volume, size).await
    }

    async fn put_volume_in(&self, pool: &str, volume: &str, size: u64) -> Result<Volume, Problem> {
        let permit = self.volume_permit("volume.put", volume).await;
        let put = PutRequest {
            labels: Labels::default(),
            spec: VolumeSpec {
                size: GiB(size),
                storage: name(pool),
            },
        };
        let options = WriteOptions::default();
        Ok(self.service.put_volume(&permit, put, options).await?.object)
    }

    async fn put_known(
        &self,
        known: &Volume,
        size: u64,
        dry_run: bool,
    ) -> Result<Applied<Volume>, Problem> {
        let permit = self.volume_permit("volume.put", known.metadata.name.as_str());
        let put = PutRequest {
            labels: known.metadata.labels.clone(),
            spec: VolumeSpec {
                size: GiB(size),
                ..known.spec.clone()
            },
        };
        let options = WriteOptions {
            if_match: Some(known.metadata.resource_version.clone()),
            dry_run,
            ..WriteOptions::default()
        };
        (self.service.put_volume(&permit.await, put, options)).await
    }

    pub(super) async fn delete_volume(&self, volume: &str) -> Result<(), Problem> {
        let permit = self.volume_permit("volume.delete", volume).await;
        let options = WriteOptions::default();
        self.service.delete_volume(&permit, options).await
    }

    fn pool_permit(&self, op: &'static str, pool: &str) -> Permit {
        permit(0, op, &Target::storage(name(pool), ME, &nodes()))
    }

    pub(super) async fn put_pool(
        &self,
        pool: &str,
        path: Option<&str>,
    ) -> Result<StoragePool, Problem> {
        self.put_pool_with(pool, path, Labels::default(), WriteOptions::default())
            .await
    }

    async fn put_pool_with(
        &self,
        pool: &str,
        path: Option<&str>,
        labels: Labels,
        options: WriteOptions,
    ) -> Result<StoragePool, Problem> {
        let put = PutRequest {
            labels,
            spec: StoragePoolSpec {
                path: path.map(str::to_owned),
            },
        };
        let permit = self.pool_permit("storage.put", pool);
        Ok(self.service.put_pool(&permit, put, options).await?.object)
    }

    pub(super) async fn delete_pool(&self, pool: &str) -> Result<(), Problem> {
        let permit = self.pool_permit("storage.delete", pool);
        let options = WriteOptions::default();
        self.service.delete_pool(&permit, options).await
    }
}

#[tokio::test]
async fn a_volume_is_what_was_asked_for() {
    let node = Fixture::new().await;
    let volume = node.put_volume("data", 5).await.unwrap();
    assert_eq!(volume.metadata.project, Some(name("lab")));
    assert_eq!(volume.metadata.id, volume.status.id.to_string());
    assert!(volume.status.allocated < 1 << 20, "{:?}", volume.status);
    assert_eq!(node.files("volumes"), 2);

    let again = node.put_volume("data", 5).await.unwrap();
    assert_eq!(again, volume);
    let smaller = node.put_volume("data", 4).await.unwrap_err();
    assert_eq!(smaller.fields[0].path, "size");

    let by_id = node.volume_permit("volume.get", &volume.metadata.id).await;
    assert_eq!(by_id.target().own.to_string(), "/volumes/data");
    assert_eq!(node.service.volume(&by_id).await.unwrap(), volume);
    node.delete_volume("data").await.unwrap();
    assert_eq!(node.files("volumes"), 0);
    let missing = node.delete_volume("data").await.unwrap_err();
    assert_eq!(missing.code, ProblemCode::NotFound);
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Damaged;

impl Record for Damaged {
    const KIND: &'static str = "volume";
    const SCHEMA: u16 = 2;

    fn key(&self) -> String {
        "damaged".into()
    }
}

#[tokio::test]
async fn a_volume_remembers_what_its_system_knows() {
    let node = Fixture::new().await;
    let volume = node.put_volume("system", 5).await.unwrap();
    let id = volume.status.id;
    let damage = node.store.write(|tx| tx.put(&Damaged, Expect::Absent));
    damage.await.unwrap();
    assert_eq!(node.service.remembered(id).await, Ok(None));
    for vm in [identity(), identity()] {
        // It may be gone before anybody notes it.
        for volume in [id, VolumeId::new(UnixMillis(NOW), rand::random())] {
            let (service, vm) = (Handle(node.service.0.clone()), vm.clone());
            let write = move |tx: &mut Tx<'_>| service.remember(tx, volume, vm);
            node.store.write(write).await.unwrap();
        }
        assert_eq!(node.service.remembered(id).await, Ok(Some(vm)));
    }

    let mend = node
        .store
        .write(|tx| tx.delete::<Damaged>("damaged", Expect::Any));
    mend.await.unwrap();
    // Whoever changes the volume knows nothing about that.
    let known = node.service.remembered(id).await;
    node.put_volume("system", 5).await.unwrap();
    assert_eq!(node.service.remembered(id).await, known);
}

#[tokio::test]
async fn a_volume_grows_together_with_the_disk_of_its_vm() {
    let node = Fixture::new().await;
    let volume = node.put_volume("data", 5).await.unwrap();
    let length = || {
        let file = PoolId(name("default"));
        let file = node
            .service
            .0
            .deps
            .host
            .paths()
            .volume(&file, &volume.status.id);
        file.metadata().unwrap().len() >> 30
    };
    let grown = node.put_volume("data", 6).await.unwrap();
    assert_eq!((grown.spec.size, length()), (GiB(6), 6));
    assert_eq!(grown.metadata.id, volume.metadata.id);
    assert_eq!(grown.metadata.generation.0, 2);

    node.add_vm(NOW, json!({ "data": { "source": { "volume": "data" } } }));
    *lock(&node.world.are_busy) = true;
    let refused = node.put_volume("data", 7).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Locked);
    let known = node.put_volume("data", 5).await.unwrap_err();
    assert!(known.fields[0].message.contains("6 GiB"), "{known:?}");
    assert_eq!(length(), 6);

    *lock(&node.world.are_busy) = false;
    lock(&node.world.growths).clear();
    let grown = node.put_volume("data", 7).await.unwrap();
    assert_eq!((grown.spec.size, length()), (GiB(7), 7));
    let heard = lock(&node.world.growths).clone();
    let growth = Growth {
        volume: volume.status.id,
        size: GiB(7),
        is_on_image: false,
    };
    assert_eq!(heard, [growth]);
}

/// Whatever happens to berthd then, the volume does not say less than its VM.
#[tokio::test]
async fn the_vm_of_a_volume_may_write_down_first_that_it_grew() {
    let node = Fixture::new().await;
    let volume = node.put_volume("data", 5).await.unwrap();
    node.add_vm(NOW, json!({ "data": { "source": { "volume": "data" } } }));
    *lock(&node.world.records) = Some(Records {
        store: node.store.clone(),
        storage: node.service.0.clone(),
    });

    assert!(node.put_known(&volume, 7, true).await.unwrap().changed);
    let grown = node.put_known(&volume, 7, false).await.unwrap();
    assert!(grown.changed);
    let grown = grown.object;
    assert_eq!(grown.spec.size, GiB(7));
    assert_eq!(grown.metadata.generation.0, 2);
    let outdated = node.put_known(&volume, 8, false).await.unwrap_err();
    assert_eq!(outdated.code, ProblemCode::PreconditionFailed);
    assert!(!node.put_known(&grown, 7, false).await.unwrap().changed);
    // The VM had it before with less, and nothing becomes smaller.
    let (id, storage) = (volume.status.id, node.service.0.clone());
    let less = (node.store).write(move |tx| storage.has_grown(tx, id, GiB(6)));
    less.await.unwrap();
    assert!(!node.put_known(&grown, 7, false).await.unwrap().changed);
}

#[tokio::test]
async fn a_new_volume_needs_a_project_that_stays() {
    let node = Fixture::new().await;
    let old = node.put_volume("old", 1).await.unwrap();
    let ask = |step| AskProject {
        project: node.lab(),
        created_at: UnixMillis(NOW),
        asked_at: UnixMillis(NOW),
        step,
    };
    let close = async |ask| {
        let write = node
            .store
            .write(move |tx| close_project(tx, &ask, UnixMillis(NOW)));
        write.await.unwrap();
    };
    close(ask(ProjectStep::Close)).await;
    let refused = node.put_volume("new", 1).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    // What is there already can still be declared again.
    assert_eq!(node.put_volume("old", 1).await.unwrap(), old);
    close(ask(ProjectStep::Open)).await;
    node.put_volume("new", 1).await.unwrap();

    lock(&node.world.policy).delete(PolicyKind::Project, &name("lab"));
    let refused = node.put_volume("late", 1).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::NotFound);
    assert_eq!(node.service.volumes(&user(0)).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_volume_is_not_in_the_next_project_of_that_name() {
    let node = Fixture::new().await;
    let left = node.put_volume("data", 1).await.unwrap();
    let earlier = node.lab();
    node.next_lab();
    let missing = node.delete_volume("data").await.unwrap_err();
    assert_eq!(missing.code, ProblemCode::NotFound);

    let next = node.put_volume("data", 2).await.unwrap();
    assert_ne!(next.metadata.id, left.metadata.id);
    let by_id = node.volume_permit("volume.get", &left.metadata.id).await;
    assert_eq!(by_id.target().its_project(), Some(earlier));
    let vm = node.add_vm(NOW, json!({ "data": { "source": { "volume": "data" } } }));
    let attached = async |volume: &Volume| {
        let permit = node.volume_permit("volume.get", &volume.metadata.id).await;
        let volume = node.service.volume(&permit).await.unwrap();
        volume.status.attached_to
    };
    assert_eq!(attached(&left).await, None);
    assert_eq!(attached(&next).await, Some(vm));
}

/// What the volumes hear when their node joins the fleet that has the policy `after`.
async fn join(node: &Fixture, before: &Policy, after: &Policy) -> Result<(), Problem> {
    let service = Handle(node.service.0.clone());
    let (before, after) = (before.clone(), after.clone());
    let joined = node.store.write(move |tx| {
        let mut projects = ProjectsAfterJoin::new(&before, &after);
        service.join_fleet(tx, &mut projects)?;
        Ok(projects.check()?)
    });
    joined.await.map_err(Problem::from)
}

#[tokio::test]
async fn a_volume_finds_its_project_again_in_another_fleet() {
    let node = Fixture::new().await;
    let data = node.put_volume("data", 1).await.unwrap();
    let first = lock(&node.world.policy).clone();
    node.next_lab();
    let second = lock(&node.world.policy).clone();
    join(&node, &first, &second).await.unwrap();
    let by_name = node.volume_permit("volume.get", "data").await;
    assert_eq!(by_name.target().its_project(), Some(node.lab()));
    let found = node.service.volume(&by_name).await.unwrap();
    assert_eq!(found.metadata.id, data.metadata.id);

    // The one that an earlier project left behind is in the way.
    let mut third = Policy::default();
    put_lab(&mut third, 3);
    *lock(&node.world.policy) = third.clone();
    node.put_volume("data", 2).await.unwrap();
    let before = node.service.volumes(&user(0)).await.unwrap();
    let refused = join(&node, &third, &second).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    assert!(refused.detail.contains("two volumes data"), "{refused}");
    assert_eq!(node.service.volumes(&user(0)).await.unwrap(), before);
    node.delete_volume(&data.metadata.id).await.unwrap();
    join(&node, &third, &second).await.unwrap();
}

#[tokio::test]
async fn an_attached_volume_is_not_deleted() {
    let node = Fixture::new().await;
    node.put_volume("data", 1).await.unwrap();
    let vm = node.add_vm(NOW, json!({ "data": { "source": { "volume": "data" } } }));
    let permit = node.volume_permit("volume.get", "data").await;
    let volume = node.service.volume(&permit).await.unwrap();
    assert_eq!(volume.status.attached_to, Some(vm));
    let refused = node.delete_volume("data").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Conflict);
    node.world.vms.lock().unwrap().clear();
    node.delete_volume("data").await.unwrap();
}

#[tokio::test]
async fn a_volume_that_the_host_refuses_does_not_exist() {
    let node = Fixture::new().await;
    let refusal = HostRefusal::new(RefusalKind::NoSpace, "the disk is full");
    node.host.refuse_next(|_| true, refusal);
    let problem = node.put_volume("data", 1).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::NoCapacity);
    let principal = user(0);
    assert_eq!(node.service.volumes(&principal).await, Ok(Vec::new()));

    // Nobody knows whether the host made this one.
    for _ in 0..2 {
        let refusal = HostRefusal::new(RefusalKind::Internal, "the connection broke");
        node.host.refuse_next(|_| true, refusal);
    }
    node.put_volume("data", 1).await.unwrap_err();
    assert_eq!(node.service.volumes(&principal).await.unwrap().len(), 1);
    assert_eq!(node.files("volumes"), 0);
    node.service.0.resume_volumes().await.unwrap();
    assert_eq!(node.files("volumes"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn equal_requests_make_one_volume() {
    let node = Fixture::new().await;
    for _ in 0..20 {
        let (one, other) = tokio::join!(node.put_volume("data", 1), node.put_volume("data", 1));
        assert_eq!(one.unwrap(), other.unwrap());
        assert_eq!(node.files("volumes"), 2);
        let (put, deleted) = tokio::join!(node.put_volume("data", 1), node.delete_volume("data"));
        deleted.unwrap();
        // Either there still was a volume, or this made a new one.
        if node.delete_volume("data").await.is_err() {
            assert_eq!(node.files("volumes"), 0, "{put:?}");
        }
    }
}

#[tokio::test]
async fn the_default_pool_is_always_there() {
    let node = Fixture::new().await;
    let pools = node.service.pools(&user(0)).await.unwrap();
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0].metadata.name, Name::default_storage());
    assert!(pools[0].status.free > 0);
    assert_eq!(
        pools[0].status.capabilities,
        StorageCapability::ALL.iter().copied().collect()
    );
    assert!(pools[0].status.lacking.is_empty());
    let kept = node.delete_pool("default").await.unwrap_err();
    assert_eq!(kept.code, ProblemCode::Conflict);
    let moved = node.put_pool("default", Some("/srv/x")).await.unwrap_err();
    assert_eq!(moved.fields[0].path, "path");

    let seen = WriteOptions {
        if_match: Some(pools[0].metadata.resource_version.clone()),
        ..WriteOptions::default()
    };
    let release = WriteOptions {
        release: true,
        ..WriteOptions::default()
    };
    node.put_pool_with("default", None, Labels::default(), release)
        .await
        .unwrap();
    let labels = Labels([("disk".parse().unwrap(), "fast".parse().unwrap())].into());
    let put = async || {
        let (labels, options) = (labels.clone(), seen.clone());
        node.put_pool_with("default", None, labels, options).await
    };
    let labelled = put().await.unwrap();
    assert_eq!(labelled.metadata.labels, labels);
    let pools = node.service.pools(&user(0)).await.unwrap();
    assert_eq!(pools[0].metadata, labelled.metadata);
    let stale = put().await.unwrap_err();
    assert_eq!(stale.code, ProblemCode::PreconditionFailed);
}

#[tokio::test]
async fn no_inspector_leaves_raw_volumes_usable() {
    use crate::inspect::Inspector;

    struct Missing;

    #[async_trait]
    impl Inspector for Missing {
        fn check_available(&self) -> Result<(), Problem> {
            Err(Problem::not_implemented("image inspection"))
        }

        async fn inspect(
            &self,
            _: std::fs::File,
            _: berth_types::ImageFormat,
        ) -> Result<u64, Problem> {
            unreachable!()
        }
    }

    let mut node = Fixture::new().await;
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(Missing);
    let pool = node
        .service
        .pool(&node.pool_permit("storage.get", "default"))
        .await
        .unwrap();
    let status = pool.status;
    assert!(status.capabilities.contains(&StorageCapability::Raw));
    assert!(!status.capabilities.contains(&StorageCapability::ImportRaw));
    assert!(status.lacking["storage.import-qcow2"].contains("image inspection"));
    assert!(status.lacking["storage.materialize"].contains("image inspection"));
    node.put_volume("blank", 1).await.unwrap();
}

#[tokio::test]
async fn a_pool_on_a_broken_disk_says_so_and_hides_no_other() {
    let node = Fixture::new().await;
    node.put_pool("attic", None).await.unwrap();
    let place = node.directory.path().join("berth/test/pools/attic");
    std::fs::remove_dir_all(&place).unwrap();
    // Every access fails, as it does with an I/O error.
    std::os::unix::fs::symlink(&place, &place).unwrap();
    let pools = node.service.pools(&user(0)).await.unwrap();
    let problems = pools.iter().map(|pool| {
        let problem = pool.status.problem.as_deref().unwrap_or_default();
        assert_eq!(
            pool.status.capabilities.is_empty(),
            pool.status.problem.is_some()
        );
        (pool.metadata.name.as_str(), problem.contains("attic"))
    });
    let problems: BTreeMap<_, _> = problems.collect();
    assert_eq!(problems, [("attic", true), ("default", false)].into());
}

#[tokio::test]
async fn a_pool_is_deleted_only_when_it_is_empty() {
    let node = Fixture::new().await;
    let outside = node.put_pool("fast", Some("/srv/berth")).await.unwrap_err();
    assert_eq!(outside.fields[0].path, "path");
    let trial = async |path| {
        let options = WriteOptions {
            dry_run: true,
            ..WriteOptions::default()
        };
        let put = node.put_pool_with("fast", path, Labels::default(), options);
        put.await
    };
    assert_eq!(trial(Some("/srv/berth")).await.unwrap_err(), outside);
    assert!(trial(None).await.unwrap().status.capabilities.is_empty());
    assert_eq!(node.service.pools(&user(0)).await.unwrap().len(), 1);
    node.put_pool("fast", None).await.unwrap();

    node.put_volume_in("fast", "data", 1).await.unwrap();
    let used = node.delete_pool("fast").await.unwrap_err();
    assert!(used.detail.contains("volume data"), "{used}");
    node.delete_volume("data").await.unwrap();
    node.delete_pool("fast").await.unwrap();
    assert_eq!(node.service.pools(&user(0)).await.unwrap().len(), 1);
    let missing = node.put_volume_in("fast", "data", 1).await.unwrap_err();
    assert_eq!(missing.fields[0].path, "storage");
}
