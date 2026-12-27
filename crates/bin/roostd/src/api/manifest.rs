//! The converger can only read. What it writes is allowed because root wrote the same into the
//! manifest of this node, and then it is root who acts.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use roost_api::{
    CreateVm, Declaration, DeleteQuery, DeleteVmQuery, ImagePath, ImageSpec, ImportQuery, KeyPath,
    Kind, MANAGER_HEADER, Manifest, ManifestImageSource, Method, NamePath, NodePath, OnRemove,
    OpSpec, PlanRequest, PoolPath, PowerQuery, Problem, ProblemCode, PutKey, PutQuery, PutRequest,
    RestartPolicy, Validate, VmPath, VolumePath, ops,
};
use roost_auth::{CONVERGER, NodeRef, PolicyKind, Principal};
use roost_privd_proto::HostMode;
use roost_service::Deps;
use roost_spec::ImageRef;
use roost_store::{Expect, Record, Store, StoreError, Tx};
use roost_transport::PeerIdentity;
use roost_types::{Manager, Name, Sha256, VmRef, VolumeRef};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest;

use super::{call::Call, routes::parse};

/// Changes whenever the content of a file may have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[derive(Default)]
struct Known {
    manifest: Option<(Stamp, Arc<Manifest>)>,
    /// The last manifest from which the store has what must outlive it.
    remembered: Option<Stamp>,
    digests: BTreeMap<Stamp, Sha256>,
}

#[derive(Clone)]
pub struct ManifestFile {
    path: Option<PathBuf>,
    /// Whose files are believed, besides those of root.
    owner: u32,
    known: Arc<Mutex<Known>>,
    #[cfg(test)]
    fixture_root: Option<PathBuf>,
}

fn untrusted(path: &Path, why: &str) -> io::Error {
    let detail = format!("{} {why}", path.display());
    io::Error::new(io::ErrorKind::PermissionDenied, detail)
}

const GROUP_OR_OTHERS_WRITE: u32 = 0o022;
const STICKY: u32 = 0o1000;

fn trusted_owner(uid: u32, owner: u32) -> bool {
    uid == 0 || uid == owner
}

impl ManifestFile {
    /// Opens a file that nobody but root and `owner` could have written or put there.
    fn open(&self, path: &Path) -> io::Result<(File, Stamp)> {
        let real = path.canonicalize()?;
        let directories = real.ancestors().skip(1).chain(path.ancestors().skip(1));
        #[cfg(test)]
        let directories = {
            let root = self.fixture_root.as_deref();
            if let Some(root) = root {
                for candidate in [path, &real] {
                    if !candidate.starts_with(root) {
                        return Err(untrusted(candidate, "is outside the manifest fixture"));
                    }
                }
            }
            // The fixture controls ownership and permissions only from its root down.
            directories.filter(move |directory| root.is_none_or(|root| directory.starts_with(root)))
        };
        for directory in directories {
            if directory.as_os_str().is_empty() {
                continue;
            }
            let metadata = fs::metadata(directory)?;
            let trusted = trusted_owner(metadata.uid(), self.owner);
            let shared = metadata.mode() & GROUP_OR_OTHERS_WRITE != 0;
            if !trusted || (shared && metadata.mode() & STICKY == 0) {
                return Err(untrusted(directory, "can be changed by others than root"));
            }
        }
        let file = File::open(&real)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(untrusted(&real, "is not a file"));
        }
        let trusted = trusted_owner(metadata.uid(), self.owner);
        if !trusted || metadata.mode() & GROUP_OR_OTHERS_WRITE != 0 {
            return Err(untrusted(&real, "can be changed by others than root"));
        }
        Ok((file, Stamp::of(&metadata)))
    }

    pub fn new(deps: &Deps) -> Self {
        let owner = match deps.host.mode() {
            HostMode::User => rustix::process::geteuid().as_raw(),
            HostMode::System => 0,
        };
        Self::at(deps.config.manifest.clone(), owner)
    }

    fn at(path: Option<PathBuf>, owner: u32) -> Self {
        Self {
            path,
            owner,
            known: Arc::default(),
            #[cfg(test)]
            fixture_root: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_fixture_root(mut self, root: &Path) -> Self {
        self.fixture_root = Some(root.to_path_buf());
        self
    }

    fn with_known<T>(&self, look: impl FnOnce(&mut Known) -> T) -> T {
        look(&mut self.known.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn load(&self, path: &Path) -> io::Result<(Stamp, Arc<Manifest>)> {
        let (file, stamp) = self.open(path)?;
        let known = self.with_known(|known| known.manifest.clone());
        if let Some(known) = known.filter(|(known, _)| *known == stamp) {
            return Ok(known);
        }
        let mut text = Vec::new();
        file.take(Manifest::MAX_LEN as u64 + 1)
            .read_to_end(&mut text)?;
        if text.len() > Manifest::MAX_LEN {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let manifest: Manifest = serde_json::from_slice(&text)?;
        if manifest.version != Manifest::VERSION {
            return Err(untrusted(path, "is for another version of Roost"));
        }
        let manifest = Arc::new(manifest);
        self.with_known(|known| known.manifest = Some((stamp, manifest.clone())));
        Ok((stamp, manifest))
    }

    fn hash(&self, path: &Path) -> io::Result<Sha256> {
        let (mut file, stamp) = self.open(path)?;
        if let Some(digest) = self.with_known(|known| known.digests.get(&stamp).copied()) {
            return Ok(digest);
        }
        let mut hasher = sha2::Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let digest = Sha256::new(hasher.finalize().into());
        // Somebody may have written to it in the meantime.
        if Stamp::of(&file.metadata()?) == stamp {
            self.with_known(|known| known.digests.insert(stamp, digest));
        }
        Ok(digest)
    }

    /// Reads files somewhere else than on a thread that serves requests.
    async fn aside<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let file = self.clone();
        tokio::task::spawn_blocking(move || read(&file))
            .await
            .map_err(io::Error::other)?
    }

    /// `None` if this node has no manifest, or none that can be believed.
    async fn read(&self, store: &Store, user_converger: bool) -> Option<Arc<Manifest>> {
        let path = self.path.clone()?;
        let (stamp, manifest) = match self.aside(move |file| file.load(&path)).await {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(%error, "the manifest is ignored, so its service can only read");
                return None;
            }
        };
        if self.with_known(|known| known.remembered != Some(stamp)) {
            if user_converger && manifest.validate().is_err() {
                tracing::warn!("cannot apply an invalid user manifest");
                return None;
            }
            let new = manifest.clone();
            match store.write(move |tx| remember(tx, &new)).await {
                Ok(()) => self.with_known(|known| known.remembered = Some(stamp)),
                // The entries before may have let data go that these ones keep.
                Err(error) => {
                    tracing::warn!(%error, "cannot remember which data may go, so its service can only read");
                    return None;
                }
            }
        }
        Some(manifest)
    }

    async fn has_digest(&self, path: &str, digest: Sha256) -> bool {
        let path = PathBuf::from(path);
        match self.aside(move |file| file.hash(&path)).await {
            Ok(found) => found == digest,
            Err(error) => {
                tracing::warn!(%error, "an image of the manifest cannot be compared");
                false
            }
        }
    }
}

/// The kind of object that an operation is about, and what it does to it.
fn kind_and_verb(op: &str) -> Option<(Kind, &str)> {
    let (kind, verb) = op.rsplit_once('.')?;
    let kind = match kind {
        "project" => Kind::Project,
        "user" => Kind::User,
        "group" => Kind::Group,
        "role" => Kind::Role,
        "acl" => Kind::AclEntry,
        "token" => Kind::Token,
        "device" => Kind::Device,
        "grant" => Kind::Grant,
        "relay" => Kind::Relay,
        "backup.key" => Kind::BackupKey,
        "node" => Kind::Node,
        "node.settings" => Kind::NodeSettings,
        "fleet.settings" => Kind::FleetSettings,
        "storage" => Kind::StoragePool,
        "image" => Kind::Image,
        "volume" => Kind::Volume,
        "vm" => Kind::Vm,
        _ => return None,
    };
    Some((kind, verb))
}

const fn policy_kind(kind: Kind) -> Option<PolicyKind> {
    Some(match kind {
        Kind::Project => PolicyKind::Project,
        Kind::User => PolicyKind::User,
        Kind::Group => PolicyKind::Group,
        Kind::Role => PolicyKind::Role,
        Kind::AclEntry => PolicyKind::Acl,
        Kind::Token => PolicyKind::Token,
        Kind::Device => PolicyKind::Device,
        Kind::Grant => PolicyKind::Grant,
        Kind::FleetSettings => PolicyKind::Settings,
        _ => return None,
    })
}

/// Whether the manifest lets its writer take over an object that nobody manages.
fn may_adopt(manifest: &Manifest, kind: Kind, name: &Name) -> bool {
    match kind {
        // They exist before anybody can declare them.
        Kind::Device | Kind::Node | Kind::NodeSettings | Kind::FleetSettings => true,
        Kind::Project => manifest.projects.get(name).is_some_and(|entry| entry.adopt),
        Kind::User => manifest.users.get(name).is_some_and(|entry| entry.adopt),
        Kind::Group => manifest.groups.get(name).is_some_and(|entry| entry.adopt),
        Kind::Role => manifest.roles.get(name).is_some_and(|entry| entry.adopt),
        Kind::AclEntry => manifest.acl.get(name).is_some_and(|entry| entry.adopt),
        Kind::Token => manifest.tokens.get(name).is_some_and(|entry| entry.adopt),
        Kind::Grant => manifest.grants.get(name).is_some_and(|entry| entry.adopt),
        Kind::Relay => manifest.relays.get(name).is_some_and(|entry| entry.adopt),
        Kind::BackupKey => (manifest.backup_keys.get(name)).is_some_and(|entry| entry.adopt),
        Kind::StoragePool => (manifest.storage_pools.get(name)).is_some_and(|entry| entry.adopt),
        Kind::Image => manifest.images.get(name).is_some_and(|entry| entry.adopt),
        Kind::Volume => manifest.volumes.get(name).is_some_and(|entry| entry.adopt),
        Kind::Vm | Kind::Invite | Kind::Unknown => false,
    }
}

/// The digests of images are not compared: they come from the plan, and the node that runs the VM
/// refuses one that its name does not mean.
fn declares_create(manifest: &Manifest, create: &CreateVm) -> bool {
    manifest.vms.get(&create.name).is_some_and(|entry| {
        let same = (&entry.project, &entry.labels, &entry.spec);
        create.id.is_none() && same == (&create.project, &create.labels, &create.spec)
    })
}

/// A VM or a volume whose data goes with its entry. Once the entry is gone, the manifest cannot say
/// it any more.
#[derive(Serialize, Deserialize)]
pub struct Disposable {
    kind: Kind,
    project: Name,
    name: Name,
}

fn disposable(kind: Kind, project: &Name, name: &Name) -> Disposable {
    Disposable {
        kind,
        project: project.clone(),
        name: name.clone(),
    }
}

impl Record for Disposable {
    const KIND: &'static str = "disposable";
    const SCHEMA: u16 = 1;

    fn key(&self) -> String {
        format!("{}/{}/{}", self.kind, self.project, self.name)
    }
}

/// Remembers which data may be deleted.
fn remember(tx: &mut Tx<'_>, manifest: &Manifest) -> Result<(), StoreError> {
    let vms = (manifest.vms.iter())
        .map(|(name, vm)| (disposable(Kind::Vm, &vm.project, name), vm.on_remove));
    let volumes = manifest.volumes.iter().map(|(name, volume)| {
        let data = disposable(Kind::Volume, &volume.project, name);
        (data, volume.on_remove)
    });
    for (data, on_remove) in vms.chain(volumes) {
        let key = data.key();
        let known = tx.get::<Disposable>(&key)?.is_some();
        match (on_remove == OnRemove::DeleteData, known) {
            (true, false) => drop(tx.put(&data, Expect::Any)?),
            (false, true) => tx.delete::<Disposable>(&key, Expect::Any)?,
            _ => {}
        }
    }
    Ok(())
}

/// One write, as the manifest has to name it.
struct Object {
    kind: Kind,
    name: Name,
    project: Option<Name>,
}

impl Call {
    /// The launch agent shares the daemon's UID, so only an explicit request to use
    /// the configured manifest can opt into the service's removal rules.
    fn user_converger(&mut self) -> Result<bool, Problem> {
        let Some(caller) = &self.caller else {
            return Ok(false);
        };
        let (
            Principal::LocalAdmin {
                node,
                uid,
                manifest: None,
            },
            PeerIdentity::Unix { uid: peer, .. },
            None,
        ) = (&caller.principal, caller.peer, &caller.proof)
        else {
            return Ok(false);
        };
        if self.deps().host.mode() != HostMode::User
            || self.api.manifest.path.is_none()
            || *node != self.me()
            || *uid != peer
            || peer != self.api.manifest.owner
            || self.header(MANAGER_HEADER)? != Some(CONVERGER)
        {
            return Ok(false);
        }
        let name = CONVERGER.parse().map_err(super::routes::invalid)?;
        let principal = Principal::Service { name, node: *node };
        if let Some(caller) = &mut self.caller {
            caller.principal = principal;
        }
        Ok(true)
    }

    /// Lets the service act as the administrator for what the manifest says.
    pub(super) async fn apply_manifest(&mut self) -> Result<(), Problem> {
        let user_converger = self.user_converger()?;
        let Some(caller) = &self.caller else {
            return Ok(());
        };
        let (Principal::Service { name, node }, None) = (&caller.principal, &caller.proof) else {
            return Ok(());
        };
        let PeerIdentity::Unix { uid, .. } = caller.peer else {
            return Ok(());
        };
        let (name, node) = (name.clone(), *node);
        if node != self.me() {
            return Ok(());
        }
        // Also for a read, which may be all that follows from an entry that keeps its data now.
        let Some(manifest) = self
            .api
            .manifest
            .read(&self.deps().store, user_converger)
            .await
        else {
            if user_converger {
                return Err(Problem::new(
                    ProblemCode::Forbidden,
                    "cannot verify the configured node manifest",
                ));
            }
            return Ok(());
        };
        let service = match self.is_shared() {
            true => Manager::from(name.clone()),
            false => Manager::on(name.clone(), node),
        };
        let is_declared = match self.spec.method {
            Method::Get => self.is_about_declared(&manifest, &service).await?,
            _ => self.is_declared(&manifest, &service).await?,
        };
        if user_converger && !is_declared && self.spec.method != Method::Get {
            return Err(Problem::new(
                ProblemCode::Forbidden,
                "the configured node manifest does not allow this change",
            ));
        }
        if is_declared && let Some(caller) = &mut self.caller {
            caller.principal = Principal::LocalAdmin {
                node,
                uid,
                manifest: Some(name),
            };
        }
        Ok(())
    }

    /// What a service reads to follow a VM that it declares, which may run on a node where the
    /// service itself is nobody. An operation only tells how a write ended.
    async fn is_about_declared(
        &self,
        manifest: &Manifest,
        service: &Manager,
    ) -> Result<bool, Problem> {
        if self.spec.id == ops::OPERATION_GET.spec.id {
            return Ok(true);
        }
        if self.spec.id != ops::VM_GET.spec.id {
            return Ok(false);
        }
        let object = self.object(Kind::Vm)?;
        let Some(vm) = &object else {
            return Ok(false);
        };
        let is_named = manifest.names(Kind::Vm, vm.project.as_ref(), &vm.name);
        Ok(is_named || self.is_managed(&object, service).await?)
    }

    async fn is_declared(&self, manifest: &Manifest, service: &Manager) -> Result<bool, Problem> {
        let is = |op: &OpSpec| op.id == self.spec.id;
        if is(ops::PLACEMENT_PLAN.spec) {
            let plan: PlanRequest = parse(&self.body)?;
            let mut vms = manifest.vms.values();
            return Ok(vms.any(|vm| vm.project == plan.project && vm.spec == plan.spec));
        }
        if is(ops::KEY_REVOKE.spec) {
            let path: KeyPath = self.path()?;
            return Ok(manifest.revoked_keys.contains(&path.key));
        }
        if self.manager()?.as_ref() != Some(service) {
            return Ok(false);
        }
        if is(ops::VM_CREATE.spec) {
            return Ok(declares_create(manifest, &parse(&self.body)?));
        }
        if is(ops::VM_RESTART.spec) {
            return self.is_declared_restart(manifest, service).await;
        }
        if is(ops::IMAGE_IMPORT.spec) {
            return self.is_declared_upload(manifest).await;
        }
        match kind_and_verb(self.spec.id) {
            Some((kind, "put")) => self.is_declared_write(manifest, kind, service).await,
            Some((kind, "delete")) => self.is_declared_removal(manifest, kind, service).await,
            _ => Ok(false),
        }
    }

    async fn is_declared_restart(
        &self,
        manifest: &Manifest,
        service: &Manager,
    ) -> Result<bool, Problem> {
        let query: PowerQuery = self.query()?;
        let object = self.object(Kind::Vm)?;
        let entry = object.as_ref().and_then(|object| {
            let entry = manifest.vms.get(&object.name)?;
            (Some(&entry.project) == object.project.as_ref()).then_some(entry)
        });
        let applies = entry.is_some_and(|entry| entry.restart == RestartPolicy::Apply);
        Ok(!query.force && applies && self.is_managed(&object, service).await?)
    }

    async fn is_declared_write(
        &self,
        manifest: &Manifest,
        kind: Kind,
        service: &Manager,
    ) -> Result<bool, Problem> {
        let query: PutQuery = self.query()?;
        let object = self.object(kind)?;
        let Some(named) = &object else {
            return Ok(false);
        };
        if query.force || (query.adopt && !may_adopt(manifest, kind, &named.name)) {
            return Ok(false);
        }
        if query.release {
            return self.is_leftover(manifest, &object, service).await;
        }
        self.is_declared_put(manifest, named).await
    }

    async fn is_declared_removal(
        &self,
        manifest: &Manifest,
        kind: Kind,
        service: &Manager,
    ) -> Result<bool, Problem> {
        let object = self.object(kind)?;
        let is_allowed = match kind {
            Kind::Vm => {
                let query: DeleteVmQuery = self.query()?;
                let keeps = query.keep_volumes || self.may_lose_data(&object).await?;
                keeps && !query.force && !query.override_manager
            }
            Kind::Volume => {
                !self.query::<DeleteQuery>()?.force && self.may_lose_data(&object).await?
            }
            _ => !self.query::<DeleteQuery>()?.force,
        };
        Ok(is_allowed && self.is_leftover(manifest, &object, service).await?)
    }

    /// Whether the last entry of a VM or a volume said that its data goes with it.
    async fn may_lose_data(&self, object: &Option<Object>) -> Result<bool, Problem> {
        let Some(Object {
            kind,
            name,
            project: Some(project),
        }) = object
        else {
            return Ok(false);
        };
        let key = disposable(*kind, project, name).key();
        let store = &self.deps().store;
        let known = store.read(move |tx| tx.get::<Disposable>(&key)).await?;
        Ok(known.is_some())
    }

    /// What the path names. `None` for an object that only its id names, which no manifest does.
    fn object(&self, kind: Kind) -> Result<Option<Object>, Problem> {
        let name = match kind {
            Kind::Vm => match self.path::<VmPath>()?.vm {
                VmRef::Name(name) => name,
                VmRef::Id(_) => return Ok(None),
            },
            Kind::Volume => match self.path::<VolumePath>()?.volume {
                VolumeRef::Name(name) => name,
                VolumeRef::Id(_) => return Ok(None),
            },
            Kind::Image => self.path::<ImagePath>()?.image,
            Kind::StoragePool => self.path::<PoolPath>()?.pool,
            Kind::Node | Kind::NodeSettings => {
                let node = self.path::<NodePath>()?.node;
                let roster = self.roster()?;
                let mut nodes = roster.facts().values();
                let known = nodes.find(|facts| match &node {
                    NodeRef::Id(id) => facts.id == *id,
                    NodeRef::Name(name) => facts.name == *name,
                });
                match known {
                    Some(facts) if kind == Kind::Node || facts.id == self.me() => {
                        facts.name.clone()
                    }
                    _ => return Ok(None),
                }
            }
            Kind::FleetSettings => Name::fleet_settings(),
            _ => self.path::<NamePath>()?.name,
        };
        let has_project = matches!(kind, Kind::Vm | Kind::Volume);
        Ok(Some(Object {
            kind,
            name,
            project: has_project.then(|| self.project()).transpose()?,
        }))
    }

    async fn is_declared_put(&self, manifest: &Manifest, object: &Object) -> Result<bool, Problem> {
        fn says<S: Serialize + DeserializeOwned>(
            manifest: &Manifest,
            object: &Object,
            body: &[u8],
        ) -> Result<Answer, Problem>
        where
            PutRequest<S>: roost_api::Payload,
        {
            let put: PutRequest<S> = parse(body)?;
            let project = object.project.as_ref();
            Ok(
                match manifest.declares(object.kind, project, &object.name, &put) {
                    Declaration::No => Answer::No,
                    Declaration::Yes => Answer::Yes,
                    Declaration::IfFile(path) => Answer::IfFile(path.to_owned()),
                },
            )
        }
        fn says_key<S: Serialize + DeserializeOwned>(
            manifest: &Manifest,
            object: &Object,
            body: &[u8],
        ) -> Result<Answer, Problem>
        where
            PutKey<S>: roost_api::Payload,
        {
            let PutKey { labels, spec, .. } = parse::<PutKey<S>>(body)?;
            let put = PutRequest { labels, spec };
            Ok(
                match manifest.declares(object.kind, None, &object.name, &put) {
                    Declaration::Yes => Answer::Yes,
                    Declaration::No | Declaration::IfFile(_) => Answer::No,
                },
            )
        }
        let body = &self.body[..];
        let answer = match object.kind {
            Kind::Project => says::<roost_auth::ProjectSpec>(manifest, object, body),
            Kind::User => says::<roost_auth::UserSpec>(manifest, object, body),
            Kind::Group => says::<roost_auth::GroupSpec>(manifest, object, body),
            Kind::Role => says::<roost_auth::RoleSpec>(manifest, object, body),
            Kind::AclEntry => says::<roost_auth::AclSpec>(manifest, object, body),
            Kind::Grant => says::<roost_auth::GrantSpec>(manifest, object, body),
            Kind::Token => says_key::<roost_auth::TokenSpec>(manifest, object, body),
            Kind::Device => says_key::<roost_auth::DeviceSpec>(manifest, object, body),
            Kind::Relay => says::<roost_api::RelaySpec>(manifest, object, body),
            Kind::BackupKey => says::<roost_api::BackupKeySpec>(manifest, object, body),
            Kind::Node => says::<roost_api::NodeSpec>(manifest, object, body),
            Kind::NodeSettings => says::<roost_api::NodeSettings>(manifest, object, body),
            Kind::FleetSettings => says::<roost_auth::FleetSettings>(manifest, object, body),
            Kind::StoragePool => says::<roost_api::StoragePoolSpec>(manifest, object, body),
            Kind::Image => says::<ImageSpec>(manifest, object, body),
            Kind::Volume => says::<roost_api::VolumeSpec>(manifest, object, body),
            Kind::Vm => says::<roost_spec::VmSpec>(manifest, object, body),
            Kind::Invite | Kind::Unknown => Ok(Answer::No),
        }?;
        match answer {
            Answer::No => Ok(false),
            Answer::Yes => Ok(true),
            Answer::IfFile(path) => {
                let put: PutRequest<ImageSpec> = parse(body)?;
                let digest = put.spec.sha256;
                Ok(self.api.manifest.has_digest(&path, digest).await)
            }
        }
    }

    /// An upload says the same as a PUT, except for the labels. Those follow with a PUT.
    async fn is_declared_upload(&self, manifest: &Manifest) -> Result<bool, Problem> {
        let query: ImportQuery = self.query()?;
        let name = self.path::<ImagePath>()?.image;
        let (Some(entry), Some(sha256), Some(format)) =
            (manifest.images.get(&name), query.sha256, query.format)
        else {
            return Ok(false);
        };
        let ManifestImageSource::File(path) = &entry.source else {
            return Ok(false);
        };
        let same = entry.format == format
            && entry.arch == query.arch
            && entry.storage == query.storage.unwrap_or_else(Name::default_storage)
            && entry.sha256.is_none_or(|declared| declared == sha256);
        if !same || query.force || (query.adopt && !entry.adopt) {
            return Ok(false);
        }
        Ok(self.api.manifest.has_digest(path, sha256).await)
    }

    /// Whether the service made the object and the manifest has dropped it since.
    async fn is_leftover(
        &self,
        manifest: &Manifest,
        object: &Option<Object>,
        service: &Manager,
    ) -> Result<bool, Problem> {
        let Some(named) = object else {
            return Ok(false);
        };
        let declared = manifest.names(named.kind, named.project.as_ref(), &named.name);
        Ok(!declared && self.is_managed(object, service).await?)
    }

    async fn is_managed(
        &self,
        object: &Option<Object>,
        service: &Manager,
    ) -> Result<bool, Problem> {
        let Some(Object {
            kind,
            name,
            project,
        }) = object
        else {
            return Ok(false);
        };
        let late = &self.deps().late;
        let project = project.clone().unwrap_or_else(Name::default_project);
        let target = match kind {
            Kind::Vm => {
                let target = late
                    .vms()?
                    .target(&VmRef::Name(name.clone()), &project)
                    .await;
                if target.is_err() {
                    let placement = late.placement()?;
                    let managed = placement.managed(service, &project, name).await;
                    return Ok(managed.is_ok());
                }
                target
            }
            Kind::Volume => {
                let volume = VolumeRef::Name(name.clone());
                late.storage()?.volume_target(&volume, &project).await
            }
            Kind::Image => {
                let image = ImageRef::Name(name.clone());
                late.storage()?.image_target(&image).await
            }
            Kind::StoragePool => late.storage()?.pool_target(name).await,
            Kind::Relay => self.relay_and_manager(name).await,
            Kind::BackupKey => self.backup_key(name).await.map(|(_, target)| target),
            Kind::Node => self.node_and_manager(&NodeRef::Name(name.clone())).await,
            // Whoever writes them compares the manager, and says who it is only for a permit.
            Kind::NodeSettings => return Ok(true),
            kind => match policy_kind(*kind) {
                Some(kind) => late.access()?.target(kind, name).await,
                None => return Ok(false),
            },
        };
        match target {
            Ok(target) => Ok(target.managed_by.as_ref() == Some(service)),
            Err(problem) if problem.code == ProblemCode::NotFound => Ok(false),
            Err(problem) => Err(problem),
        }
    }
}

enum Answer {
    No,
    Yes,
    IfFile(String),
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use roost_api::OPS;

    use super::*;

    fn directory() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("roost-test-")
            .tempdir_in(std::env::temp_dir().canonicalize().unwrap())
            .unwrap()
    }

    fn fixture(root: &Path) -> ManifestFile {
        ManifestFile::at(None, me()).with_fixture_root(root)
    }

    fn allow(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn assert_untrusted(error: io::Error, path: &Path) {
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            format!("{} can be changed by others than root", path.display())
        );
    }

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[test]
    fn a_manifest_that_others_can_change_is_ignored() {
        let root = directory();
        let path = root.path().join("manifest.json");
        fs::write(
            &path,
            r#"{ "version": 1, "projects": { "lab": { "spec": {} } } }"#,
        )
        .unwrap();
        let load = || fixture(root.path()).load(&path);
        assert_eq!(load().unwrap().1.projects.len(), 1);

        allow(&path, 0o664);
        assert_untrusted(load().unwrap_err(), &path);
        allow(&path, 0o644);
        allow(root.path(), 0o777);
        assert_untrusted(load().unwrap_err(), root.path());
        // Others can add files here, but not replace those of somebody else.
        allow(root.path(), 0o1777);
        assert!(load().is_ok());
    }

    #[test]
    fn only_root_and_the_configured_owner_are_trusted() {
        let owner = 42;
        assert!(trusted_owner(0, owner));
        assert!(trusted_owner(owner, owner));
        assert!(!trusted_owner(43, owner));
    }

    #[test]
    fn a_link_counts_as_the_file_and_the_place_that_it_leads_to() {
        let root = directory();
        let targets = root.path().join("targets");
        let links = root.path().join("links");
        fs::create_dir(&targets).unwrap();
        fs::create_dir(&links).unwrap();
        let target = targets.join("manifest.json");
        fs::write(&target, r#"{ "version": 1 }"#).unwrap();
        let link = links.join("manifest.json");
        symlink(&target, &link).unwrap();
        let load = || fixture(root.path()).load(&link);
        assert!(load().is_ok());
        allow(&targets, 0o777);
        assert_untrusted(load().unwrap_err(), &targets);
        allow(&targets, 0o700);
        allow(&links, 0o777);
        assert_untrusted(load().unwrap_err(), &links);
    }

    #[test]
    fn a_manifest_fixture_is_independent_of_its_ancestors() {
        let temp = directory();
        let outer = temp.path().join("outer");
        let root = outer.join("fixture");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("manifest.json");
        fs::write(&path, r#"{ "version": 1 }"#).unwrap();
        allow(&outer, 0o777);

        let error = ManifestFile::at(None, me()).load(&path).unwrap_err();
        assert_untrusted(error, &outer);
        assert!(fixture(&root).load(&path).is_ok());

        let outside = outer.join("manifest.json");
        fs::write(&outside, r#"{ "version": 1 }"#).unwrap();
        let link = root.join("link.json");
        symlink(&outside, &link).unwrap();
        let error = fixture(&root).load(&link).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            format!("{} is outside the manifest fixture", outside.display())
        );
    }

    #[test]
    fn a_new_manifest_replaces_the_one_that_is_known() {
        let root = directory();
        let path = root.path().join("manifest.json");
        let file = fixture(root.path());
        for count in 1..4 {
            let projects: BTreeMap<_, _> = (0..count)
                .map(|n| (format!("p{n}"), serde_json::json!({ "spec": {} })))
                .collect();
            let text = serde_json::json!({ "version": 1, "projects": projects });
            let next = root.path().join("next");
            fs::write(&next, text.to_string()).unwrap();
            fs::rename(&next, &path).unwrap();
            assert_eq!(file.load(&path).unwrap().1.projects.len(), count);
        }
        fs::write(&path, r#"{ "version": 2 }"#).unwrap();
        assert!(file.load(&path).is_err());
    }

    #[test]
    fn a_digest_is_that_of_the_content() {
        let root = directory();
        let path = root.path().join("disk");
        let file = fixture(root.path());
        for content in ["one", "another"] {
            fs::write(&path, content).unwrap();
            assert_eq!(file.hash(&path).unwrap(), Sha256::of(content.as_bytes()));
            assert_eq!(file.hash(&path).unwrap(), Sha256::of(content.as_bytes()));
        }
    }

    #[test]
    fn every_kind_that_can_be_put_is_known() {
        for spec in OPS {
            if spec.id.ends_with(".put") {
                assert!(kind_and_verb(spec.id).is_some(), "{}", spec.id);
            }
        }
        for op in ["vm.exec", "fleet.claim", "access.effective"] {
            let known = kind_and_verb(op);
            assert!(
                !matches!(known, Some((_, "put" | "delete" | "create"))),
                "{op}"
            );
        }
    }
}
