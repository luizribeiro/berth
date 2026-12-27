//! Services of which a test decides what they say.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use roost_api::{
    Applied, Backup, BackupAccess, BackupVm, CloneVm, Event, EventQuery, Image, ImageSpec,
    ImageState, ImageStatus, Kind, LeaseReply, LeaseRequest, LocateReply, LocateRequest, Metadata,
    OpenedBackup, Operation, PatchVm, Problem, ProblemCode, PutRequest, PutVm, Quota,
    RestoreBackup, SelfInfo, SelfMetadata, SettleRequest, StoragePool, StoragePoolSpec,
    UnleaseRequest, Vm, VmCreated, VmLog, Volume, VolumeSpec,
};
use roost_auth::{Demand, Lease, Permit, Principal, Signed, Target, WorkloadId};
use roost_fleet_core::{ImageFacts, VmRecord};
use roost_service::{
    About, BackupService, BoxRead, DeleteOptions, FillVolumes, Growth, GuestRefusals, ImageContent,
    ImageSource, ImportImage, PowerOptions, PowerVerb, StorageService, StreamRequest, TakeBackup,
    VmService, VmStream, WantedBackup, WorkloadService, WriteOptions, projects::ProjectsAfterJoin,
};
use roost_spec::{CloudInitSpec, GuestIdentity, ImageRef};
use roost_store::{StoreError, Tx};
use roost_transport::BoxIo;
use roost_types::{
    BackupId, Generation, GuestMetadata, ImageFormat, Incarnation, Labels, Manager, Name, NodeId,
    OperationId, Sha256, UniqueName, UnixMillis, VmId, VmRef, VolumeId, VolumeRef,
};
use tokio::sync::{mpsc, watch};

/// Knows one guest.
#[derive(Default)]
pub struct OneGuest(pub Mutex<Option<WorkloadId>>);

/// With the project that each is in.
pub type BackedUp = Arc<Mutex<Vec<(Backup, Option<UniqueName>)>>>;

/// Backups that nobody can read, so that only the decision about them counts.
#[derive(Default)]
pub struct SomeBackups(pub BackedUp);

impl SomeBackups {
    fn find(&self, id: BackupId) -> Result<(Backup, Option<UniqueName>), Problem> {
        let all = self.0.lock().unwrap();
        let found = all.iter().find(|(backup, _)| backup.id == id);
        found
            .cloned()
            .ok_or_else(|| Problem::new(ProblemCode::NotFound, "there is no such backup"))
    }
}

#[async_trait]
impl BackupService for SomeBackups {
    async fn choose_root(&self, _wanted: WantedBackup<'_>) -> Result<Name, Problem> {
        unsupported()
    }

    async fn take(&self, _backup: TakeBackup) -> Result<(), Problem> {
        unsupported()
    }

    async fn finish(&self, _root: &Name, _vm: VmId, _backup: BackupId) -> Result<(), Problem> {
        unsupported()
    }

    async fn give_up(&self, _root: &Name, _vm: VmId, _backup: BackupId) {}

    async fn list(&self) -> Result<(Vec<Backup>, Vec<String>), Problem> {
        let all = self.0.lock().unwrap();
        let backups = all.iter().map(|(backup, _)| backup.clone());
        Ok((backups.collect(), vec!["a disk is not there".to_owned()]))
    }

    async fn target(&self, backup: BackupId) -> Result<Target, Problem> {
        let (backup, project) = self.find(backup)?;
        Ok(Target::backup(backup.id, backup.vm, backup.node, project))
    }

    async fn backup(&self, permit: &Permit) -> Result<Backup, Problem> {
        Ok(self.find(permit.backup_id()?)?.0)
    }

    async fn open(&self, permit: &Permit) -> Result<OpenedBackup, Problem> {
        permit.require("backup.open")?;
        unsupported()
    }

    async fn delete(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("backup.delete")?;
        let id = permit.backup_id()?;
        self.0.lock().unwrap().retain(|(backup, _)| backup.id != id);
        Ok(())
    }

    async fn check_access(
        &self,
        permit: &Permit,
        _access: &BackupAccess,
    ) -> Result<Backup, Problem> {
        Ok(self.find(permit.backup_id()?)?.0)
    }

    async fn accept_key(&self, permit: &Permit, _access: BackupAccess) -> Result<Backup, Problem> {
        Ok(self.find(permit.backup_id()?)?.0)
    }

    fn forget_key(&self, _door: &str) {}

    async fn fill(&self, _volumes: FillVolumes) -> Result<(), Problem> {
        unsupported()
    }
}

fn unsupported<T>() -> Result<T, Problem> {
    Err(Problem::not_implemented("this fake"))
}

#[async_trait]
impl WorkloadService for OneGuest {
    async fn attach(&self, _vm: VmId, _incarnation: Incarnation, _conn: BoxIo) {}

    async fn identity(&self, vm: VmId, incarnation: Incarnation) -> Result<WorkloadId, Problem> {
        let guest = self.0.lock().unwrap().clone();
        let guest = guest.filter(|who| (who.vm, who.incarnation) == (vm, incarnation));
        guest.ok_or_else(|| Problem::new(ProblemCode::Unauthenticated, "the VM is gone"))
    }

    async fn refused(&self, _refusals: GuestRefusals) -> Result<(), Problem> {
        Ok(())
    }

    async fn self_info(&self, permit: &Permit) -> Result<SelfInfo, Problem> {
        permit.require("self.get")?;
        unsupported()
    }

    async fn metadata(&self, permit: &Permit) -> Result<SelfMetadata, Problem> {
        permit.require("self.metadata")?;
        unsupported()
    }

    async fn quota(&self, permit: &Permit) -> Result<Quota, Problem> {
        permit.require("self.quota")?;
        unsupported()
    }

    async fn ready(&self, permit: &Permit) -> Result<(), Problem> {
        permit.require("self.ready")?;
        Ok(())
    }

    async fn delete_self(&self, permit: &Permit) -> Result<Operation, Problem> {
        permit.require("self.delete")?;
        unsupported()
    }

    async fn lease(
        &self,
        _who: &WorkloadId,
        _grant: Option<&Name>,
        _demand: &Demand,
    ) -> Result<Signed<Lease>, Problem> {
        unsupported()
    }

    async fn settle(&self, _record: Signed<VmRecord>) -> Result<(), Problem> {
        Ok(())
    }

    async fn release(&self, _vm: VmId) -> Result<(), Problem> {
        Ok(())
    }

    async fn grant_lease(
        &self,
        permit: &Permit,
        _request: LeaseRequest,
    ) -> Result<LeaseReply, Problem> {
        permit.require("noderpc.lease")?;
        unsupported()
    }

    async fn settle_lease(&self, permit: &Permit, _request: SettleRequest) -> Result<(), Problem> {
        permit.require("noderpc.settle")?;
        Ok(())
    }

    async fn end_lease(&self, permit: &Permit, _request: UnleaseRequest) -> Result<(), Problem> {
        permit.require("noderpc.unlease")?;
        Ok(())
    }
}

/// The real VMs, with streams that repeat what they get. The fake backend has no guest to talk to.
pub struct Echo {
    pub vms: Arc<dyn VmService>,
    /// Streams that the guest has open.
    pub open: watch::Sender<usize>,
    pub managers: Managers,
    pub rival: Rival,
    pub meanwhile: Meanwhile,
}

/// Who manages which VM, for a test that decides about it.
pub type Managers = Arc<Mutex<BTreeMap<VmId, Manager>>>;

/// What somebody else changes after the next patch was allowed and before it is stored.
pub type Rival = Arc<Mutex<Option<PatchVm>>>;

/// What happens after the VMs were read the next time and before anybody uses what was read.
pub type Meanwhile = Arc<Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>>;

impl Echo {
    fn manage(&self, target: &mut Target) {
        let managers = self.managers.lock().unwrap();
        if let Some(manager) = target.vm.and_then(|vm| managers.get(&vm)) {
            target.managed_by = Some(manager.clone());
        }
    }
}

#[async_trait]
impl VmService for Echo {
    fn join_fleet(&self, _: &mut Tx<'_>, _: &mut ProjectsAfterJoin<'_>) -> Result<(), StoreError> {
        Ok(())
    }

    async fn list(&self, principal: &Principal) -> Result<Vec<Vm>, Problem> {
        let read = self.vms.list(principal).await;
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        read
    }

    async fn target(&self, vm: &VmRef, project: &Name) -> Result<Target, Problem> {
        let mut target = self.vms.target(vm, project).await?;
        self.manage(&mut target);
        Ok(target)
    }

    async fn targets(&self) -> Result<BTreeMap<VmId, Target>, Problem> {
        let mut targets = self.vms.targets().await?;
        targets.values_mut().for_each(|target| self.manage(target));
        Ok(targets)
    }

    async fn get(&self, permit: &Permit) -> Result<Vm, Problem> {
        self.vms.get(permit).await
    }

    async fn put(
        &self,
        permit: &Permit,
        vm: PutVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        self.vms.put(permit, vm, options).await
    }

    async fn patch(
        &self,
        permit: &Permit,
        patch: PatchVm,
        options: WriteOptions,
    ) -> Result<Applied<Vm>, Problem> {
        let rival = self.rival.lock().unwrap().take();
        if let Some(rival) = rival {
            let theirs = self.vms.patch(permit, rival, WriteOptions::default());
            theirs.await.unwrap();
        }
        self.vms.patch(permit, patch, options).await
    }

    async fn delete(&self, permit: &Permit, options: DeleteOptions) -> Result<Operation, Problem> {
        self.vms.delete(permit, options).await
    }

    async fn power(
        &self,
        permit: &Permit,
        verb: PowerVerb,
        options: PowerOptions,
    ) -> Result<Operation, Problem> {
        self.vms.power(permit, verb, options).await
    }

    async fn set_paused(&self, permit: &Permit, paused: bool) -> Result<Operation, Problem> {
        self.vms.set_paused(permit, paused).await
    }
    async fn unlock(&self, permit: &Permit) -> Result<Vm, Problem> {
        self.vms.unlock(permit).await
    }

    async fn rename(&self, permit: &Permit, name: Name) -> Result<Vm, Problem> {
        self.vms.rename(permit, name).await
    }

    async fn clone_vm(
        &self,
        permit: &Permit,
        clone: CloneVm,
        seen: &str,
    ) -> Result<VmCreated, Problem> {
        self.vms.clone_vm(permit, clone, seen).await
    }

    async fn back_up(&self, permit: &Permit, backup: BackupVm) -> Result<Operation, Problem> {
        self.vms.back_up(permit, backup).await
    }

    async fn restore_over(
        &self,
        permit: &Permit,
        opens: &Permit,
        access: BackupAccess,
    ) -> Result<Operation, Problem> {
        self.vms.restore_over(permit, opens, access).await
    }

    async fn restore_beside(
        &self,
        permit: &Permit,
        restore: RestoreBackup,
    ) -> Result<VmCreated, Problem> {
        self.vms.restore_beside(permit, restore).await
    }

    async fn stream(&self, permit: &Permit, request: StreamRequest) -> Result<VmStream, Problem> {
        permit.require(match request {
            StreamRequest::Console { .. } => "vm.console",
            StreamRequest::Exec(_) => "vm.exec",
            StreamRequest::Connect { .. } => "vm.connect",
        })?;
        // Everything else reaches the guest through its agent.
        let forward = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40_022);
        let forward = matches!(request, StreamRequest::Connect { .. }).then_some(forward);
        let (input, mut said) = mpsc::channel(16);
        let (answer, output) = mpsc::channel(16);
        self.open.send_modify(|open| *open += 1);
        let open = self.open.clone();
        tokio::spawn(async move {
            while let Some(frame) = said.recv().await {
                if answer.send(frame).await.is_err() {
                    break;
                }
            }
            open.send_modify(|open| *open -= 1);
        });
        Ok(VmStream {
            input,
            output,
            forward,
        })
    }

    async fn processes(&self, permit: &Permit) -> Result<roost_api::VmProcesses, Problem> {
        self.vms.processes(permit).await
    }

    async fn log(&self, permit: &Permit, previous: bool) -> Result<VmLog, Problem> {
        self.vms.log(permit, previous).await
    }

    async fn grow_volume(&self, growth: Growth, dry_run: bool) -> Result<(), Problem> {
        self.vms.grow_volume(growth, dry_run).await
    }

    async fn operations(&self, principal: &Principal) -> Result<Vec<Operation>, Problem> {
        self.vms.operations(principal).await
    }

    async fn operation_target(&self, operation: OperationId) -> Result<Target, Problem> {
        self.vms.operation_target(operation).await
    }

    async fn operation(&self, permit: &Permit) -> Result<Operation, Problem> {
        self.vms.operation(permit).await
    }

    async fn events(
        &self,
        principal: &Principal,
        query: EventQuery,
    ) -> Result<mpsc::Receiver<Event>, Problem> {
        self.vms.events(principal, query).await
    }

    async fn records(&self) -> Result<Vec<Signed<VmRecord>>, Problem> {
        self.vms.records().await
    }

    async fn held(&self, permit: &Permit, request: LocateRequest) -> Result<LocateReply, Problem> {
        self.vms.held(permit, request).await
    }
}

/// Knows images, and nothing else that storage does.
#[derive(Default)]
pub struct Pictures(Mutex<Vec<Image>>);

fn picture(node: NodeId, called: Name, size: u64, used_by: Vec<VmId>) -> Image {
    Image {
        kind: Kind::Image,
        metadata: Metadata {
            id: called.to_string(),
            name: called,
            project: None,
            project_id: None,
            labels: Labels::default(),
            generation: Generation(1),
            resource_version: "1".to_owned(),
            managed_by: None,
            created_at: UnixMillis(0),
            owner: None,
            partial: false,
        },
        spec: ImageSpec {
            url: None,
            sha256: Sha256::new([0; 32]),
            format: ImageFormat::Raw,
            arch: None,
            storage: Name::default_storage(),
        },
        status: ImageStatus {
            state: ImageState::Ready,
            node,
            size,
            virtual_size: size,
            imported_at: None,
            used_by,
        },
    }
}

impl Pictures {
    pub fn add(&self, node: NodeId, called: &str, used_by: Vec<VmId>) {
        let image = picture(node, called.parse().unwrap(), 1, used_by);
        self.0.lock().unwrap().push(image);
    }
}

#[async_trait]
impl StorageService for Pictures {
    fn join_fleet(&self, _: &mut Tx<'_>, _: &mut ProjectsAfterJoin<'_>) -> Result<(), StoreError> {
        Ok(())
    }

    async fn image_target(&self, image: &ImageRef) -> Result<Target, Problem> {
        match image {
            ImageRef::Name(name) => Ok(Target::image(name.clone(), NodeId::new([0; 16]))),
            ImageRef::Digest(_) => unsupported(),
        }
    }

    async fn images(&self, _principal: &Principal) -> Result<Vec<Image>, Problem> {
        Ok(self.0.lock().unwrap().clone())
    }

    async fn image(&self, permit: &Permit) -> Result<Image, Problem> {
        permit.require("image.get")?;
        Ok(self.0.lock().unwrap()[0].clone())
    }

    async fn put_image(
        &self,
        _permit: &Permit,
        _image: PutRequest<ImageSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Image>, Problem> {
        unsupported()
    }

    async fn import_image(
        &self,
        permit: &Permit,
        _import: ImportImage,
        mut bytes: BoxRead,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        permit.require("image.import")?;
        let read = tokio::io::copy(&mut bytes, &mut tokio::io::sink()).await;
        let size = read.map_err(|error| Problem::new(ProblemCode::Invalid, error.to_string()))?;
        let called = "uploaded".parse().unwrap();
        Ok(picture(NodeId::new([0; 16]), called, size, Vec::new()))
    }

    async fn convert_image(
        &self,
        permit: &Permit,
        _request: roost_api::ConvertImage,
        _options: WriteOptions,
    ) -> Result<Image, Problem> {
        permit.require("image.convert")?;
        Ok(picture(
            NodeId::new([0; 16]),
            "converted".parse().unwrap(),
            512,
            Vec::new(),
        ))
    }

    async fn delete_image(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unsupported()
    }

    async fn pin_images(&self, _names: &BTreeSet<Name>) -> Result<BTreeMap<Name, Sha256>, Problem> {
        unsupported()
    }

    async fn ensure_image(
        &self,
        _image: &ImageRef,
        _pin: Sha256,
        _storage: &Name,
        _sources: &[ImageSource],
    ) -> Result<ImageFacts, Problem> {
        unsupported()
    }

    async fn open_content(
        &self,
        _permit: &Permit,
        _digest: &Sha256,
        _name: Option<&Name>,
    ) -> Result<ImageContent, Problem> {
        unsupported()
    }

    async fn volume_target(&self, _volume: &VolumeRef, _project: &Name) -> Result<Target, Problem> {
        unsupported()
    }

    async fn volumes(&self, _principal: &Principal) -> Result<Vec<Volume>, Problem> {
        unsupported()
    }

    async fn volume(&self, _permit: &Permit) -> Result<Volume, Problem> {
        unsupported()
    }

    async fn put_volume(
        &self,
        _permit: &Permit,
        _volume: PutRequest<VolumeSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<Volume>, Problem> {
        unsupported()
    }

    async fn delete_volume(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unsupported()
    }

    fn remember(&self, _: &mut Tx<'_>, _: VolumeId, _: GuestIdentity) -> Result<(), StoreError> {
        Ok(unsupported()?)
    }

    async fn remembered(&self, _volume: VolumeId) -> Result<Option<GuestIdentity>, Problem> {
        unsupported()
    }

    async fn pool_target(&self, _pool: &Name) -> Result<Target, Problem> {
        unsupported()
    }

    async fn pools(&self, _principal: &Principal) -> Result<Vec<StoragePool>, Problem> {
        unsupported()
    }

    async fn pool(&self, _permit: &Permit) -> Result<StoragePool, Problem> {
        unsupported()
    }

    async fn put_pool(
        &self,
        _permit: &Permit,
        _pool: PutRequest<StoragePoolSpec>,
        _options: WriteOptions,
    ) -> Result<Applied<StoragePool>, Problem> {
        unsupported()
    }

    async fn delete_pool(&self, _permit: &Permit, _options: WriteOptions) -> Result<(), Problem> {
        unsupported()
    }

    async fn build_seed(
        &self,
        _metadata: &GuestMetadata,
        _cloud_init: &CloudInitSpec,
        _agent: Option<&Path>,
    ) -> Result<Vec<u8>, Problem> {
        Ok(Vec::new())
    }
}
