use berth_api::{Image, ImageSpec, ImageState};
use berth_auth::{Creator, OwnerChain};
use berth_privd_proto::{CoreRequest, VolumeOp};
use berth_service::{ImageSource, ImportImage, KeptVolume, VolumeBase};
use berth_spec::ImageRef;
use berth_types::{GiB, ImageFormat, VolumeId};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use super::*;
use crate::qcow2::tests as qcow2;

const DAY: u64 = 24 * 3_600_000;

struct FixedInspector(Result<u64, Problem>);

#[async_trait]
impl crate::inspect::Inspector for FixedInspector {
    async fn inspect(&self, _image: std::fs::File, _format: ImageFormat) -> Result<u64, Problem> {
        self.0.clone()
    }
}

impl Fixture {
    /// What is left of berthd after a crash.
    fn restart(&mut self) {
        let Self {
            host,
            clock,
            world,
            store,
            server,
            ..
        } = self;
        self.service = service(host, clock, world, store, server);
    }

    async fn image_permit(&self, uid: u32, op: &'static str, image: &str) -> Permit {
        let target = self.service.image_target(&image.parse().unwrap()).await;
        permit(uid, op, &target.unwrap())
    }

    async fn import_as(
        &self,
        uid: u32,
        image: &str,
        content: &[u8],
        import: ImportImage,
    ) -> Result<Image, Problem> {
        let permit = self.image_permit(uid, "image.import", image).await;
        let bytes = Box::pin(io::Cursor::new(content.to_vec()));
        let options = WriteOptions::default();
        self.service
            .import_image(&permit, import, bytes, options)
            .await
    }

    async fn import(&self, image: &str, content: &[u8]) -> Result<Image, Problem> {
        self.import_as(0, image, content, upload(content)).await
    }

    async fn put_with(
        &self,
        uid: u32,
        image: &str,
        spec: ImageSpec,
        options: WriteOptions,
    ) -> Result<(bool, Image), Problem> {
        let permit = self.image_permit(uid, "image.put", image).await;
        let put = PutRequest {
            labels: Labels::default(),
            spec,
        };
        let applied = self.service.put_image(&permit, put, options).await?;
        Ok((applied.changed, applied.object))
    }

    async fn put(&self, uid: u32, image: &str, spec: ImageSpec) -> Result<Image, Problem> {
        let put = self.put_with(uid, image, spec, WriteOptions::default());
        Ok(put.await?.1)
    }

    async fn image(&self, image: &str) -> Result<Image, Problem> {
        let permit = self.image_permit(0, "image.get", image).await;
        self.service.image(&permit).await
    }

    async fn delete(&self, image: &str) -> Result<(), Problem> {
        let permit = self.image_permit(0, "image.delete", image).await;
        let options = WriteOptions::default();
        self.service.delete_image(&permit, options).await
    }

    async fn ensure(&self, image: &str, content: &[u8]) -> Result<u64, Problem> {
        let (image, storage) = (image.parse().unwrap(), Name::default_storage());
        let ensured = self
            .service
            .ensure_image(&image, Sha256::of(content), &storage, &[]);
        Ok(ensured.await?.virtual_size)
    }

    /// The state of an image once nothing happens to it any more.
    async fn settled(&self, image: &str) -> ImageState {
        let state = async || self.image(image).await.unwrap().status.state;
        until(image, async || {
            matches!(state().await, ImageState::Ready | ImageState::Failed { .. })
        })
        .await;
        state().await
    }

    /// Begins to download an image that never arrives as a whole.
    async fn begin(&self, uid: u32, image: &str, content: &[u8]) {
        let url = self.server.serve_half(image, content);
        let put = self.put(uid, image, spec(Some(url), content)).await;
        put.unwrap();
        let received = content.len() as u64 / 2;
        let half = ImageState::Downloading { received };
        until(image, async || {
            self.image(image).await.unwrap().status.state == half
        })
        .await;
    }

    async fn no_downloads_are_left(&self) {
        until("free places", async || {
            self.service.0.downloading.available_permits() == 4
        })
        .await;
        assert_eq!(self.files("staging"), 0);
    }

    /// The disk of a VM that was deleted and left it behind.
    async fn add_overlay(&self, content: &[u8]) -> VolumeId {
        let vm = VmId::new(UnixMillis(NOW), rand::random());
        let id = VolumeId::new(UnixMillis(NOW), rand::random());
        self.service
            .0
            .ask(CoreRequest::AllocateUid { vm })
            .await
            .unwrap();
        let create = VolumeOp::CreateOverlay {
            id,
            vm,
            pool: PoolId(Name::default_storage()),
            base: Sha256::of(content),
            size: GiB(10),
        };
        self.service.0.ask(create).await.unwrap();
        self.service
            .0
            .ask(VolumeOp::Detach { id, vm })
            .await
            .unwrap();
        id
    }
}

fn upload(content: &[u8]) -> ImportImage {
    ImportImage {
        sha256: Sha256::of(content),
        format: ImageFormat::Qcow2,
        arch: None,
        storage: Name::default_storage(),
    }
}

fn spec(url: Option<String>, content: &[u8]) -> ImageSpec {
    ImageSpec {
        url,
        sha256: Sha256::of(content),
        format: ImageFormat::Qcow2,
        arch: None,
        storage: Name::default_storage(),
    }
}

/// A valid image that differs from others by `n`.
fn qcow2(n: u8) -> Vec<u8> {
    let mut image = qcow2::header();
    let last = image.len() - 1;
    image[last] = n;
    image
}

const DISK: u64 = 10 << 30;

#[cfg(all(target_os = "macos", not(feature = "wasmi-image-worker")))]
#[tokio::test]
async fn unavailable_inspection_blocks_images_before_a_transfer_or_write() {
    let mut node = Fixture::new().await;
    let inspector = crate::inspect::ImageInspector::probe(std::env::current_exe()).await;
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(inspector);
    let refused = |problem: Problem| {
        assert_eq!(problem.code, ProblemCode::NotImplemented);
        assert!(problem.detail.contains("image inspection on macOS"));
        assert_eq!(problem.hint.as_deref(), Some("use a blank raw volume"));
    };
    let content = qcow2(1);
    let url = node.server.serve("image", &content);
    refused(
        node.put(0, "fetch", spec(Some(url), &content))
            .await
            .unwrap_err(),
    );
    refused(
        node.import_as(0, "upload", b"wrong digest", upload(&content))
            .await
            .unwrap_err(),
    );
    let copied = node
        .service
        .ensure_image(
            &ImageRef::Name(name("copy")),
            Sha256::of(&content),
            &Name::default_storage(),
            &[ImageSource::Node(PEER)],
        )
        .await;
    refused(copied.unwrap_err());
    assert!(node.service.0.image_rows().await.unwrap().is_empty());
    assert_eq!(node.server.requests(), 0);
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));
}

#[cfg(any(
    target_os = "linux",
    all(
        target_os = "macos",
        target_arch = "aarch64",
        feature = "wasmi-image-worker"
    )
))]
#[tokio::test]
async fn a_missing_worker_has_an_actionable_refusal_without_its_path() {
    let mut node = Fixture::new().await;
    let path = node.directory.path().join("private-worker-path");
    let inspector = crate::inspect::ImageInspector::probe(Ok(path)).await;
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(inspector);
    let problem = node.import("debian", &qcow2(1)).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::Unavailable);
    assert_eq!(
        problem.detail,
        "image isolation is unavailable on this node"
    );
    assert!(problem.hint.unwrap().contains("use a blank volume"));
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));
}

#[tokio::test]
async fn an_image_can_be_deleted_on_a_full_disk() {
    let node = Fixture::new().await;
    node.import("debian", &qcow2(1)).await.unwrap();
    node.store.fill_disk().await.unwrap();
    let full = node.import("alpine", &qcow2(2)).await.unwrap_err();
    assert!(full.detail.contains("disk is full"), "{full}");
    node.delete("debian").await.unwrap();
    // What the host has of the other one is not forgotten.
    node.clock.0.store(NOW + DAY, Ordering::Relaxed);
    node.service.0.sweep().await.unwrap();
    assert_eq!(node.files("images"), 0);
}

#[tokio::test]
async fn an_uploaded_image_can_be_used() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let image = node.import("debian", &content).await.unwrap();
    assert_eq!(image.status.state, ImageState::Ready);
    assert_eq!(image.status.size, content.len() as u64);
    assert_eq!(image.status.virtual_size, DISK);
    assert_eq!((node.files("staging"), node.files("images")), (0, 2));

    let names = [name("debian")].into();
    let pins = node.service.pin_images(&names).await.unwrap();
    assert_eq!(pins[&name("debian")], Sha256::of(&content));
    assert_eq!(node.ensure("debian", &content).await, Ok(DISK));
    let digest = format!("sha256:{}", Sha256::of(&content));
    assert_eq!(node.ensure(&digest, &content).await, Ok(DISK));

    let names = [name("debian"), name("fedora")].into();
    let problem = node.service.pin_images(&names).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::NotFound);
}

/// Ends with an error instead of an end, like a connection that breaks.
struct Broken(io::Cursor<Vec<u8>>);

impl AsyncRead for Broken {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let read = Pin::new(&mut self.0).poll_read(cx, buffer);
        if buffer.filled().len() == before {
            return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
        }
        read
    }
}

#[tokio::test]
async fn an_upload_that_is_not_what_was_promised_leaves_nothing() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let short = &content[..content.len() - 1];
    let refused = node.import_as(0, "debian", short, upload(&content)).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Unprocessable);

    let permit = node.image_permit(0, "image.import", "debian").await;
    let bytes = Box::pin(Broken(io::Cursor::new(short.to_vec())));
    let options = WriteOptions::default();
    let cut = node
        .service
        .import_image(&permit, upload(&content), bytes, options)
        .await;
    assert_eq!(cut.unwrap_err().code, ProblemCode::Invalid);

    assert_eq!((node.files("staging"), node.files("images")), (0, 0));
    let missing = node.image("debian").await.unwrap_err();
    assert_eq!(missing.code, ProblemCode::NotFound);
}

#[tokio::test]
async fn images_that_lead_elsewhere_are_not_admitted() {
    let node = Fixture::new().await;
    let mut backed = qcow2(1);
    qcow2::put(&mut backed, 8, &200u64.to_be_bytes());
    qcow2::put(&mut backed, 16, &11u32.to_be_bytes());
    qcow2::put(&mut backed, 200, b"/etc/passwd");
    let mut split = qcow2(1);
    qcow2::put(&mut split, 72, &4u64.to_be_bytes());
    for hostile in [backed, split] {
        let problem = node.import("hostile", &hostile).await.unwrap_err();
        assert_eq!(problem.code, ProblemCode::Unprocessable);
    }
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));

    let raw = ImportImage {
        format: ImageFormat::Raw,
        ..upload(&[7; 512])
    };
    let raw = node.import_as(0, "raw", &[7; 512], raw).await.unwrap();
    assert_eq!(raw.status.virtual_size, 512);
    let undeclared = node.import("raw", &[8; 512]).await.unwrap_err();
    assert!(undeclared.detail.contains("not a qcow2"), "{undeclared}");
}

#[tokio::test]
async fn a_digest_alone_gives_nobody_an_image() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("secret", &content).await.unwrap();

    let refused = node.put(1, "mine", spec(None, &content)).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    // Neither does a URL that leads nowhere, whatever others upload later.
    let nowhere = Some(node.server.url("nothing"));
    node.put(1, "mine", spec(nowhere, &content)).await.unwrap();
    assert!(matches!(
        node.settled("mine").await,
        ImageState::Failed { .. }
    ));
    node.ensure("mine", &content).await.unwrap_err();
    let permit = permit(0, "image.get", &Target::image(name("mine"), ME));
    let image = node.service.image(&permit).await.unwrap();
    assert_eq!(image.status.virtual_size, 0);

    // But whoever has the content may name it, and so may who can use it already.
    let own = node.import_as(1, "mine", &content, upload(&content)).await;
    assert_eq!(own.unwrap().status.state, ImageState::Ready);
    lock(&node.world.rights).push((Privilege::ImageUse, ScopePath::Image(name("mine"))));
    let other = node.put(1, "other", spec(None, &content)).await.unwrap();
    assert_eq!(other.status.state, ImageState::Ready);
    assert_eq!(node.files("images"), 2);
}

#[tokio::test]
async fn a_name_that_moved_no_longer_fits_the_pin() {
    let node = Fixture::new().await;
    let (old, new) = (qcow2(1), qcow2(2));
    node.import("debian", &old).await.unwrap();
    let vm = node.add_vm(NOW, json!({ "root": { "source": { "image": "debian" } } }));
    assert_eq!(node.image("debian").await.unwrap().status.used_by, [vm]);

    node.clock.0.store(NOW + 1, Ordering::Relaxed);
    let moved = node.import("debian", &new).await.unwrap();
    assert_eq!(moved.metadata.generation.0, 2);
    assert_eq!(moved.status.used_by, []);
    let problem = node.ensure("debian", &old).await.unwrap_err();
    assert_eq!(problem.code, ProblemCode::PinMismatch);
    node.ensure("debian", &new).await.unwrap();
}

#[tokio::test]
async fn export_requires_a_permit_for_the_name_and_its_current_digest() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let digest = node.import("debian", &content).await.unwrap().spec.sha256;
    let other = node.import("fedora", &qcow2(2)).await.unwrap().spec.sha256;
    let image = name("debian");
    let target = node
        .service
        .image_target(&ImageRef::Name(image.clone()))
        .await
        .unwrap();
    let uses = [berth_auth::Use {
        privilege: Privilege::ImageUse,
        target: &target,
    }];
    let request = AccessRequest {
        op: "image.export",
        privilege: Privilege::ImageRead,
        guest: GuestExposure::Never,
        principal: &user(0),
        target: &target,
        uses: &uses,
        demand: None,
        grant: None,
        manager: None,
    };
    let export = with_policy(|context| authorize(context, &request)).unwrap();
    let read = permit(0, "image.get", &target);
    let without_use = permit(0, "image.export", &target);
    let mut opened = node
        .service
        .open_content(&export, &digest, Some(&image))
        .await
        .unwrap();
    let mut bytes = Vec::new();
    opened.bytes.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, content);
    for (permission, pin, named, code) in [
        (&read, digest, Some(&image), ProblemCode::Forbidden),
        (&without_use, digest, Some(&image), ProblemCode::Forbidden),
        (&export, digest, None, ProblemCode::Forbidden),
        (
            &export,
            other,
            Some(&name("fedora")),
            ProblemCode::Forbidden,
        ),
        (&export, other, Some(&image), ProblemCode::PinMismatch),
    ] {
        let refused = node.service.open_content(permission, &pin, named).await;
        assert_eq!(refused.err().unwrap().code, code);
    }
}

#[tokio::test]
async fn another_node_gets_only_what_it_can_name() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("debian", &content).await.unwrap();
    let target = node.service.image_target(&"debian".parse().unwrap()).await;
    // The permit of a node, which only `authorize` gives.
    let target = target.unwrap();
    let request = AccessRequest {
        op: "image.content",
        privilege: Privilege::NodeRpc,
        guest: GuestExposure::Never,
        principal: &Principal::Node { node: ME },
        target: &target,
        uses: &[],
        demand: None,
        grant: None,
        manager: None,
    };
    let permit = with_policy(|context| authorize(context, &request)).unwrap();
    let digest = Sha256::of(&content);

    for known in [None, Some(name("debian"))] {
        let opened = node.service.open_content(&permit, &digest, known.as_ref());
        let mut opened = opened.await.unwrap();
        assert_eq!(
            (opened.facts.digest, opened.facts.virtual_size),
            (digest, DISK)
        );
        let mut bytes = Vec::new();
        opened.bytes.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, content);
    }
    let refusals = [
        (digest, Some("fedora"), ProblemCode::PinMismatch),
        (Sha256::of(b""), Some("debian"), ProblemCode::PinMismatch),
        (Sha256::of(b""), None, ProblemCode::NotFound),
    ];
    for (digest, known, code) in refusals {
        let known = known.map(name);
        let opened = node.service.open_content(&permit, &digest, known.as_ref());
        assert_eq!(opened.await.err().unwrap().code, code);
    }
}

#[tokio::test]
async fn an_image_can_come_from_a_node_that_knows_it_by_the_same_name() {
    let (node, other) = (Fixture::new().await, Fixture::new().await);
    let content = qcow2(1);
    other.import("debian", &content).await.unwrap();
    let peer = |sends| {
        *lock(&node.world.peer) = Some(Peer {
            storage: Arc::clone(&other.service.0),
            sends,
        });
    };
    let (pin, pool) = (Sha256::of(&content), Name::default_storage());
    let from_peers = async |image: &str| {
        let sources = [ImageSource::Node(ME), ImageSource::Node(PEER)];
        let image = image.parse().unwrap();
        let ensured = node.service.ensure_image(&image, pin, &pool, &sources);
        ensured.await.map(|facts| facts.virtual_size)
    };

    peer(Sends::SomethingElse);
    let refused = from_peers("debian").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::Unprocessable);
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));
    peer(Sends::Image);
    let refused = from_peers("fedora").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::PinMismatch);

    let both = tokio::join!(from_peers("debian"), from_peers("debian"));
    assert_eq!(both, (Ok(DISK), Ok(DISK)));
    assert_eq!((node.files("staging"), node.files("images")), (0, 2));
    // A copy has no name here, and having it does not make other names mean it.
    assert_eq!(node.service.images(&user(0)).await, Ok(Vec::new()));
    let refused = from_peers("fedora").await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::PinMismatch);

    lock(&node.world.peer).take();
    assert_eq!(from_peers(&format!("sha256:{pin}")).await, Ok(DISK));
}

#[tokio::test]
async fn a_slow_node_holds_up_nobody_else() {
    let (node, other) = (Fixture::new().await, Fixture::new().await);
    let content = qcow2(1);
    other.import("debian", &content).await.unwrap();
    *lock(&node.world.peer) = Some(Peer {
        storage: Arc::clone(&other.service.0),
        sends: Sends::Nothing,
    });
    let (image, pool) = ("debian".parse().unwrap(), Name::default_storage());
    let sources = [ImageSource::Node(PEER)];
    let copy = node
        .service
        .ensure_image(&image, Sha256::of(&content), &pool, &sources);
    let others = async {
        until("a copy", async || node.files("staging") == 1).await;
        node.import("mine", &content).await.unwrap();
        node.ensure("mine", &content).await.unwrap();
        node.delete("mine").await.unwrap();
    };
    tokio::select! {
        copied = copy => panic!("{copied:?}"),
        () = others => {}
    }
}

#[tokio::test]
async fn an_image_goes_with_its_last_name_unless_it_is_used() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("debian", &content).await.unwrap();
    node.put(0, "alias", spec(None, &content)).await.unwrap();

    node.add_vm(NOW, json!({ "root": { "source": { "image": "alias" } } }));
    let used = node.delete("alias").await.unwrap_err();
    assert_eq!(used.code, ProblemCode::Conflict);
    let vm = lock(&node.world.vms)[0].metadata.name.clone();
    assert!(used.detail.ends_with(&format!(" {vm}")), "{used}");
    lock(&node.world.vms).clear();
    node.delete("alias").await.unwrap();
    assert_eq!(node.files("images"), 2);

    // No VM knows about the volume, but the host does.
    let volume = node.add_overlay(&content).await;
    let used = node.delete("debian").await.unwrap_err();
    assert_eq!(used.code, ProblemCode::Conflict);
    node.ensure("debian", &content).await.unwrap();
    node.service
        .0
        .ask(VolumeOp::Remove { id: volume })
        .await
        .unwrap();
    node.delete("debian").await.unwrap();
    assert_eq!(node.files("images"), 0);
    assert_eq!(
        node.delete("debian").await.unwrap_err().code,
        ProblemCode::NotFound
    );
}

#[tokio::test]
async fn a_disk_can_outlive_its_vm_and_still_needs_its_image() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("debian", &content).await.unwrap();
    let vm = node.add_vm(NOW, json!({ "root": { "source": { "image": "debian" } } }));
    let base = VolumeBase {
        digest: Sha256::of(&content),
        format: ImageFormat::Qcow2,
    };
    let chain = OwnerChain::new(Creator::LocalAdmin { node: ME, uid: 0 }, vm, ME);
    let knows = identity();
    let keep = async |id| {
        let volume = KeptVolume {
            id,
            vm,
            project: node.lab(),
            name: name("web-root"),
            storage: Name::default_storage(),
            size: GiB(10),
            base: Some(base),
            chain: chain.clone(),
            identity: Some(knows.clone()),
        };
        let storage = node.service.0.clone();
        let kept = node.store.write(move |tx| storage.keep_volume(tx, volume));
        kept.await.unwrap();
    };
    let first = node.add_overlay(&content).await;
    let second = node.add_overlay(&content).await;
    keep(first).await;
    keep(first).await;
    keep(second).await;
    let other = format!("disk-{second}");
    let volumes = node.service.volumes(&user(0)).await.unwrap();
    let names: Vec<_> = volumes
        .iter()
        .map(|volume| volume.metadata.name.as_str())
        .collect();
    assert_eq!(names, [other.as_str(), "web-root"]);
    assert_eq!(node.service.volume_base(first).await, Ok(Some(base)));
    let remembered = node.service.remembered(first).await;
    assert_eq!(remembered, Ok(Some(knows)));
    let target = "web-root".parse().unwrap();
    let target = node.service.volume_target(&target, &name("lab")).await;
    assert_eq!(target.unwrap().chain, Some(chain));

    // The VM still runs from its disks.
    assert_eq!(volumes[0].status.attached_to, Some(vm));
    let used = node.delete_volume("web-root").await.unwrap_err();
    assert_eq!(used.code, ProblemCode::Conflict);
    let free = node.store.write(move |tx| Storage::let_go(tx, first));
    free.await.unwrap();
    let volumes = node.service.volumes(&user(0)).await.unwrap();
    let attached = volumes.iter().map(|volume| volume.status.attached_to);
    assert_eq!(attached.collect::<Vec<_>>(), [Some(vm), None]);
    node.world.vms.lock().unwrap().clear();
    let dry_run = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    for options in [dry_run, WriteOptions::default()] {
        let permit = node.image_permit(0, "image.delete", "debian").await;
        let used = node.service.delete_image(&permit, options).await;
        let used = used.unwrap_err();
        assert_eq!(used.code, ProblemCode::Conflict);
        assert!(used.detail.contains("web-root"), "{used}");
    }
    for volume in ["web-root", &other] {
        node.delete_volume(volume).await.unwrap();
    }
    node.delete("debian").await.unwrap();
    assert_eq!((node.files("volumes"), node.files("images")), (0, 0));
}

#[tokio::test]
async fn a_pool_stays_while_it_has_the_content_of_an_image() {
    let node = Fixture::new().await;
    node.put_pool("fast", None).await.unwrap();
    let content = qcow2(1);
    let import = ImportImage {
        storage: name("fast"),
        ..upload(&content)
    };
    node.import_as(0, "debian", &content, import).await.unwrap();
    // This name says another pool, but the content does not move.
    node.put(0, "alias", spec(None, &content)).await.unwrap();
    node.delete("debian").await.unwrap();
    let used = node.delete_pool("fast").await.unwrap_err();
    assert!(used.detail.ends_with("used by image alias"), "{used}");

    node.import("alias", &qcow2(2)).await.unwrap();
    let used = node.delete_pool("fast").await.unwrap_err();
    let digest = Sha256::of(&content).to_string();
    assert!(used.detail.contains(&digest), "{used}");
    node.clock.0.store(NOW + DAY, Ordering::Relaxed);
    node.service.0.sweep().await.unwrap();
    node.delete_pool("fast").await.unwrap();
}

#[tokio::test]
async fn content_without_a_name_is_removed_when_nothing_needs_it() {
    let node = Fixture::new().await;
    let (old, new) = (qcow2(1), qcow2(2));
    node.import("debian", &old).await.unwrap();
    let volume = node.add_overlay(&old).await;
    node.import("debian", &new).await.unwrap();

    let sweep_after = async |days: u64| {
        node.clock.0.store(NOW + days * DAY, Ordering::Relaxed);
        node.service.0.sweep().await.unwrap();
        node.files("images")
    };
    assert_eq!(sweep_after(0).await, 4);
    assert_eq!(sweep_after(1).await, 4);
    node.service
        .0
        .ask(VolumeOp::Remove { id: volume })
        .await
        .unwrap();
    // The last try counts as a use.
    assert_eq!(sweep_after(1).await, 4);
    lock(&node.world.settings).keep_unused_hours = Some(49);
    assert_eq!(sweep_after(3).await, 4);
    lock(&node.world.settings).keep_unused_hours = Some(48);
    assert_eq!(sweep_after(3).await, 2);
    node.ensure("debian", &new).await.unwrap();
}

#[tokio::test]
async fn one_image_that_cannot_be_removed_does_not_keep_the_others() {
    let node = Fixture::new().await;
    for n in 1..=3 {
        node.import("debian", &qcow2(n)).await.unwrap();
    }
    let refusal = HostRefusal::new(RefusalKind::Internal, "a broken disk");
    let removal = |request: &HostRequest| {
        matches!(
            request,
            HostRequest::Storage(StorageRequest::RemoveImage { .. })
        )
    };
    node.host.refuse_next(removal, refusal);
    node.clock.0.store(NOW + DAY, Ordering::Relaxed);
    node.service.0.sweep().await.unwrap();
    assert_eq!(node.files("images"), 4);
    node.service.0.sweep().await.unwrap();
    assert_eq!(node.files("images"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_is_never_given_to_content_that_goes_away() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    for _ in 0..50 {
        node.import("debian", &content).await.unwrap();
        let (put, deleted) = tokio::join!(
            node.put(0, "alias", spec(None, &content)),
            node.delete("debian"),
        );
        deleted.unwrap();
        match put {
            Ok(_) => {
                node.ensure("alias", &content).await.unwrap();
                node.delete("alias").await.unwrap();
            }
            Err(problem) => assert_eq!(problem.code, ProblemCode::Conflict),
        }
        assert_eq!(node.files("images"), 0);

        node.import("debian", &content).await.unwrap();
        let (imported, deleted) =
            tokio::join!(node.import("alias", &content), node.delete("debian"));
        imported.unwrap();
        deleted.unwrap();
        node.ensure("alias", &content).await.unwrap();
        node.delete("alias").await.unwrap();
    }
}

#[tokio::test]
async fn an_image_is_downloaded_once_for_everybody() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    let image = node.put(0, "debian", spec(Some(url), &content)).await;
    assert_ne!(image.unwrap().status.state, ImageState::Ready);

    let ensure = || node.ensure("debian", &content);
    let ensured = tokio::join!(ensure(), ensure(), ensure());
    assert_eq!(ensured, (Ok(DISK), Ok(DISK), Ok(DISK)));
    assert_eq!(node.server.requests(), 1);
    assert_eq!(node.settled("debian").await, ImageState::Ready);
    assert_eq!((node.files("staging"), node.files("images")), (0, 2));
}

#[tokio::test]
async fn a_download_ends_when_nobody_wants_it() {
    let node = Fixture::new().await;
    let (content, other) = (qcow2(1), qcow2(2));
    // As many as there are places.
    for image in ["deleted", "changed", "uploaded"] {
        node.begin(0, image, &content).await;
    }
    node.begin(0, "moved", &other).await;
    let url = node.server.serve("next", &content);
    let next = node.put(0, "next", spec(Some(url), &content)).await;
    let waiting = ImageState::Downloading { received: 0 };
    assert_eq!(next.unwrap().status.state, waiting);

    let (gone, moved, ()) = tokio::join!(
        node.ensure("deleted", &content),
        node.ensure("moved", &other),
        async {
            node.delete("deleted").await.unwrap();
            assert_eq!(node.settled("next").await, ImageState::Ready);
            // Whoever waits gets the image from where it is now.
            let url = node.server.serve("elsewhere", &other);
            let image = spec(Some(url), &other);
            node.put(0, "moved", image).await.unwrap();
        }
    );
    assert_eq!(gone.unwrap_err().code, ProblemCode::PinMismatch);
    assert_eq!(moved, Ok(DISK));
    let last = qcow2(3);
    let url = Some(node.server.serve("last", &last));
    node.put(0, "changed", spec(url, &last)).await.unwrap();
    assert_eq!(node.settled("changed").await, ImageState::Ready);
    node.import("uploaded", &content).await.unwrap();
    node.no_downloads_are_left().await;
}

#[tokio::test]
async fn a_slow_download_holds_up_nobody_else() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("debian", &content).await.unwrap();
    lock(&node.world.rights).push((
        Privilege::StorageModify,
        ScopePath::Storage(Name::default_storage()),
    ));
    node.begin(1, "mine", &content).await;

    let others = async {
        node.ensure("debian", &content).await.unwrap();
        node.put(0, "alias", spec(None, &content)).await.unwrap();
        node.service.0.sweep().await.unwrap();
        for image in ["alias", "debian"] {
            node.delete(image).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(30), others)
        .await
        .unwrap();
    // A name that is not proven does not keep the content of others.
    assert_eq!(node.files("images"), 0);
    node.delete("mine").await.unwrap();
    node.no_downloads_are_left().await;
}

#[tokio::test]
async fn a_failed_download_says_why_and_can_be_repeated() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let failed = async |url: String, reason: &str| {
        let image = spec(Some(url), &content);
        node.put(0, "debian", image).await.unwrap();
        match node.settled("debian").await {
            ImageState::Failed { reason: found } => assert!(found.contains(reason), "{found}"),
            state => panic!("{state:?}"),
        }
    };
    failed(node.server.url("nothing"), "404").await;
    failed(node.server.serve("other", b"other"), "has the digest").await;
    let plain = node.server.redirect("plain", "http://127.0.0.1/x");
    failed(plain, "https only").await;
    let endless = node.server.redirect("endless", "endless");
    failed(endless, "too often").await;
    failed(node.server.announce("huge", 1 << 40), "64 GiB").await;
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));

    let unreachable = "https://127.0.0.1:1/debian?token=secret".to_owned();
    let image = spec(Some(unreachable), &content);
    node.put(0, "debian", image).await.unwrap();
    let ImageState::Failed { reason } = node.settled("debian").await else {
        panic!("nobody listens there");
    };
    assert!(!reason.contains("secret"), "{reason}");

    let late = node.server.url("late");
    failed(late.clone(), "404").await;
    let url = node.server.serve("late", &content);
    assert_eq!(late, url);
    let moved = node.server.redirect("moved", "late");
    let image = spec(Some(moved), &content);
    node.put(0, "debian", image).await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Ready);
}

#[tokio::test]
async fn a_worker_timeout_leaves_a_pull_eligible_for_startup_recovery() {
    let mut node = Fixture::new().await;
    let timeout = Problem::new(ProblemCode::Timeout, "inspecting the image took too long");
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(FixedInspector(Err(timeout)));
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    node.put(0, "debian", spec(Some(url), &content))
        .await
        .unwrap();
    assert_eq!(
        node.ensure("debian", &content).await.unwrap_err().code,
        ProblemCode::Timeout
    );
    assert_eq!(
        node.settled("debian").await,
        ImageState::Failed {
            reason: "inspecting the image took too long".to_owned(),
        }
    );
    assert_eq!((node.files("staging"), node.files("images")), (0, 0));

    let saved = node
        .service
        .0
        .image_row(&name("debian"))
        .await
        .unwrap()
        .unwrap();
    let mut previous = saved.record.clone();
    previous.proven = true;
    previous.failure = Some("a previous download failed".to_owned());
    let version = saved.version;
    node.store
        .write(move |tx| tx.put(&previous, berth_store::Expect::Version(version)))
        .await
        .unwrap();
    assert_eq!(
        node.ensure("debian", &content).await.unwrap_err().code,
        ProblemCode::Timeout
    );
    let unchanged = node
        .service
        .0
        .image_row(&name("debian"))
        .await
        .unwrap()
        .unwrap();
    assert!(unchanged.record.proven);
    assert_eq!(
        unchanged.record.failure.as_deref(),
        Some("a previous download failed")
    );

    node.store
        .write(move |tx| {
            tx.put(
                &saved.record,
                berth_store::Expect::Version(unchanged.version),
            )
        })
        .await
        .unwrap();
    node.restart();
    assert_eq!(
        node.image("debian").await.unwrap().status.state,
        ImageState::Pending
    );
    node.service.0.resume_images().await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Ready);
}

#[tokio::test]
async fn a_pull_waiter_sees_a_worker_failure_and_can_retry_the_same_image() {
    use std::sync::atomic::AtomicBool;

    struct Once(AtomicBool);

    #[async_trait]
    impl crate::inspect::Inspector for Once {
        async fn inspect(&self, image: std::fs::File, format: ImageFormat) -> Result<u64, Problem> {
            if self.0.swap(false, Ordering::Relaxed) {
                return Err(Problem::new(
                    ProblemCode::Unavailable,
                    "image isolation is unavailable on this node",
                )
                .with_hint("ask the node administrator to check the sandbox"));
            }
            crate::inspect::Inspector::inspect(&InProcess, image, format).await
        }
    }

    let mut node = Fixture::new().await;
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(Once(AtomicBool::new(true)));
    let content = qcow2(1);
    let image = spec(Some(node.server.serve("debian", &content)), &content);
    node.put(0, "debian", image.clone()).await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Failed {
        reason: "image isolation is unavailable on this node (ask the node administrator to check the sandbox)".to_owned(),
    });
    let row = node
        .service
        .0
        .image_row(&name("debian"))
        .await
        .unwrap()
        .unwrap();
    assert!(row.record.failure.is_none());
    let mut preview = image.clone();
    preview.sha256 = Sha256::of(b"another image");
    let dry = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    let (_, previewed) = node.put_with(0, "debian", preview, dry).await.unwrap();
    assert_eq!(previewed.status.state, ImageState::Pending);
    assert!(matches!(
        node.image("debian").await.unwrap().status.state,
        ImageState::Failed { .. }
    ));
    node.put(0, "debian", image).await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Ready);
}

#[tokio::test]
async fn new_root_certificates_count_without_a_restart() {
    // The environment of a test cannot change while others run, so it is that of a child.
    const VARIABLE: &str = "SSL_CERT_FILE";
    const FILE: &str = "installed-later.pem";
    let file = std::env::var_os(VARIABLE).map(std::path::PathBuf::from);
    let Some(file) = file.filter(|file| file.ends_with(FILE)) else {
        let directory = tempfile::tempdir().unwrap();
        let name = "tests::images::new_root_certificates_count_without_a_restart";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(VARIABLE, directory.path().join(FILE))
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
        return;
    };

    let mut node = Fixture::new().await;
    node.server.roots.clear();
    node.restart();
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    let image = spec(Some(url), &content);
    node.put(0, "debian", image.clone()).await.unwrap();
    let ImageState::Failed { reason } = node.settled("debian").await else {
        panic!("nobody vouches for the server");
    };
    assert!(reason.contains("ca-certificates"), "{reason}");

    std::fs::write(file, &node.server.pem).unwrap();
    node.put(0, "debian", image).await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Ready);
}

#[tokio::test]
async fn private_addresses_are_for_who_configures_storage() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    let by_name = url.replace("127.0.0.1", "localhost");
    for (image, url) in [("by-address", &url), ("by-name", &by_name)] {
        let image_spec = spec(Some(url.clone()), &content);
        node.put(1, image, image_spec.clone()).await.unwrap();
        let ImageState::Failed { reason } = node.settled(image).await else {
            panic!("{image} was downloaded");
        };
        assert!(reason.contains("not at a public address"), "{reason}");
        node.ensure(image, &content).await.unwrap_err();
        assert_eq!(node.server.requests(), 0);
    }

    lock(&node.world.rights).push((
        Privilege::StorageModify,
        ScopePath::Storage(Name::default_storage()),
    ));
    for (image, url) in [("by-address", url), ("by-name", by_name)] {
        node.delete(image).await.unwrap();
        node.put(1, image, spec(Some(url), &content)).await.unwrap();
        assert_eq!(node.settled(image).await, ImageState::Ready, "{image}");
    }
}

#[tokio::test]
async fn a_node_can_name_hosts_near_it_for_everybody() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    let by_name = url.replace("127.0.0.1", "localhost");
    let name_hosts = |hosts: &[&str]| {
        let hosts = hosts.iter().map(|&host| host.to_owned());
        lock(&node.world.settings).private_hosts = hosts.collect();
    };
    for (image, url, host) in [
        ("by-address", url.clone(), "127.0.0.1"),
        ("by-name", by_name, "localhost"),
    ] {
        // Neither by another name of the same host.
        name_hosts(if host == "localhost" {
            &["127.0.0.1"]
        } else {
            &["localhost"]
        });
        let image_spec = spec(Some(url), &content);
        node.put(1, image, image_spec.clone()).await.unwrap();
        let ImageState::Failed { reason } = node.settled(image).await else {
            panic!("{image} was downloaded");
        };
        assert!(reason.contains("images.privateHosts"), "{reason}");
        name_hosts(&[host]);
        node.ensure(image, &content).await.unwrap();
        node.delete(image).await.unwrap();
    }
}

#[tokio::test]
async fn a_host_near_the_node_leads_to_no_other() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let target = node.server.serve("debian", &content);
    let redirects = [
        ("localhost", "127.0.0.1"),
        ("localhost", "0x7f.1"),
        ("localhost", "[::ffff:127.0.0.1]"),
        ("localhost", "localhost@127.0.0.1"),
        ("127.0.0.1", "localhost"),
    ];
    for (n, (allowed, other)) in redirects.into_iter().enumerate() {
        lock(&node.world.settings).private_hosts = [allowed.to_owned()].into();
        let to = target.replace("127.0.0.1", other);
        let moved = node.server.redirect(&format!("moved{n}"), &to);
        let url = moved.replace("127.0.0.1", allowed);
        node.put(1, "debian", spec(Some(url), &content))
            .await
            .unwrap();
        let ImageState::Failed { reason } = node.settled("debian").await else {
            panic!("{to} was downloaded");
        };
        assert!(reason.contains("images.privateHosts"), "{to}: {reason}");
        assert_eq!(node.server.requests(), n + 1, "only the redirects");
        node.delete("debian").await.unwrap();
    }
}

#[tokio::test]
async fn a_node_says_how_large_an_image_may_be() {
    let node = Fixture::new().await;
    lock(&node.world.settings).max_size_gib = Some(GiB(0));
    let refused = node.import("debian", &qcow2(1)).await.unwrap_err();
    assert_eq!(refused.code, ProblemCode::TooLarge);
    assert!(refused.detail.contains("0 GiB on this node"), "{refused}");
    lock(&node.world.settings).max_size_gib = Some(GiB(1));
    node.import("debian", &qcow2(1)).await.unwrap();
}

#[tokio::test]
async fn a_download_goes_on_after_a_restart() {
    let mut node = Fixture::new().await;
    let content = qcow2(1);
    let url = node.server.serve("debian", &content);
    let half = node.server.serve_half("debian", &content);
    assert_eq!(url, half);
    node.put(0, "debian", spec(Some(url), &content))
        .await
        .unwrap();
    node.server.serve("debian", &content);
    node.restart();
    node.service.0.resume().await.unwrap();
    assert_eq!(node.settled("debian").await, ImageState::Ready);
}

#[tokio::test]
async fn writes_keep_to_their_conditions() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let as_nix = WriteOptions {
        manager: Some(name("nix").into()),
        ..WriteOptions::default()
    };
    let dry = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    let put = async |options: &WriteOptions| {
        let put = node.put_with(0, "debian", spec(None, &content), options.clone());
        put.await.map_err(|problem| problem.code)
    };

    // The converger learns that it has to upload the image, and nothing is stored.
    let (changed, _) = put(&dry).await.unwrap();
    assert!(changed);
    assert_eq!(
        node.image("debian").await.unwrap_err().code,
        ProblemCode::NotFound
    );

    let first = node.import("debian", &content).await.unwrap();
    assert!(!put(&dry).await.unwrap().0);
    assert_eq!(put(&as_nix).await, Err(ProblemCode::ExistsUnmanaged));
    let adopt = WriteOptions {
        adopt: true,
        ..as_nix.clone()
    };
    let before = node.image_permit(0, "image.delete", "debian").await;
    let (changed, adopted) = put(&adopt).await.unwrap();
    assert!(changed);
    assert_eq!(adopted.metadata.managed_by, Some(name("nix").into()));
    assert_eq!(adopted.metadata.generation, first.metadata.generation);
    assert!(!put(&as_nix).await.unwrap().0);

    assert_eq!(
        put(&WriteOptions::default()).await,
        Err(ProblemCode::ManagedByOther)
    );
    // Whoever asked before it had a manager was not asked whether he may override one.
    let force = WriteOptions {
        force: true,
        ..WriteOptions::default()
    };
    let deleted = node.service.delete_image(&before, force.clone()).await;
    assert_eq!(deleted.unwrap_err().code, ProblemCode::ManagedByOther);
    assert!(!put(&force).await.unwrap().0);
    let stale = WriteOptions {
        if_match: Some(first.metadata.resource_version),
        ..as_nix.clone()
    };
    assert_eq!(put(&stale).await, Err(ProblemCode::PreconditionFailed));
    let release = WriteOptions {
        release: true,
        ..as_nix
    };
    let (_, released) = put(&release).await.unwrap();
    assert_eq!(released.metadata.managed_by, None);
    assert_eq!(released.spec, first.spec);
}

#[tokio::test]
async fn a_permit_for_another_operation_is_refused() {
    let node = Fixture::new().await;
    let permit = node.image_permit(0, "image.get", "debian").await;
    let options = WriteOptions::default();
    let refused = node.service.delete_image(&permit, options).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Forbidden);
    let image = ImageRef::Digest(Sha256::of(b""));
    let unknown = node.service.image_target(&image).await;
    assert_eq!(unknown.unwrap_err().code, ProblemCode::NotFound);
}

#[tokio::test]
async fn expansion_creates_only_an_unnamed_verified_cache_entry() {
    let node = Fixture::new().await;
    let pool = Name::default_storage();
    let mut image = qcow2(1);
    qcow2::put(&mut image, 24, &512u64.to_be_bytes());
    node.import("arm", &image).await.unwrap();
    let pin = Sha256::of(&image);
    let raw = Sha256::of(&[0; 512]);
    let (first, second) = tokio::join!(
        node.service.raw_image(pin, &pool),
        node.service.raw_image(pin, &pool)
    );
    assert_eq!(first.unwrap(), raw);
    assert_eq!(second.unwrap(), raw);
    assert_eq!(node.service.raw_image(raw, &pool).await.unwrap(), raw);
    let cached = node.service.0.content(&raw).await.unwrap().unwrap();
    assert_eq!(cached.virtual_size, 512);
    assert_eq!(cached.format, ImageFormat::Raw);
    assert_eq!((node.files("images"), node.files("staging")), (4, 0));
    assert_eq!(node.service.0.image_rows().await.unwrap().len(), 1);
    assert!(node.service.0.open_content(&raw, None).await.is_err());
}

#[tokio::test]
async fn conversion_keeps_the_source_open_without_holding_its_turn() {
    use crate::{
        inspect::{InProcess, Inspector},
        staging::Staged,
    };
    use tokio::{sync::Notify, time::timeout};

    #[derive(Default)]
    struct PauseExpansion {
        started: Arc<Notify>,
        removed: Arc<Notify>,
    }

    #[async_trait]
    impl Inspector for PauseExpansion {
        async fn inspect(&self, image: std::fs::File, format: ImageFormat) -> Result<u64, Problem> {
            InProcess.inspect(image, format).await
        }

        async fn expand(
            &self,
            image: std::fs::File,
            digest: Sha256,
            size: u64,
            staged: &mut Staged,
        ) -> Result<Sha256, Problem> {
            self.started.notify_one();
            self.removed.notified().await;
            InProcess.expand(image, digest, size, staged).await
        }
    }

    let mut node = Fixture::new().await;
    let mut image = qcow2(1);
    qcow2::put(&mut image, 24, &512u64.to_be_bytes());
    node.import("source", &image).await.unwrap();
    let pin = Sha256::of(&image);
    let pause = PauseExpansion::default();
    let (started, removed) = (pause.started.clone(), pause.removed.clone());
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(pause);

    let pool = Name::default_storage();
    let convert = node.service.0.raw_image(pin, &pool);
    let delete = async {
        started.notified().await;
        node.delete("source").await.unwrap();
        assert!(node.service.0.content(&pin).await.unwrap().is_none());
        removed.notify_one();
    };
    let (converted, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(convert, delete)
    })
    .await
    .expect("deletion must not wait for expansion");
    assert_eq!(converted.unwrap(), Sha256::of(&[0; 512]));
    assert_eq!((node.files("images"), node.files("staging")), (2, 0));
}

#[tokio::test]
async fn invalid_cluster_tables_never_publish_a_partial_raw_image() {
    let node = Fixture::new().await;
    let mut image = qcow2(1);
    qcow2::put(&mut image, 24, &512u64.to_be_bytes());
    qcow2::put(&mut image, 3 << 16, &(5u64 << 16).to_be_bytes());
    node.import("bad", &image).await.unwrap();
    let problem = node
        .service
        .raw_image(Sha256::of(&image), &Name::default_storage())
        .await
        .unwrap_err();
    assert_eq!(problem.code, ProblemCode::Unprocessable);
    assert_eq!((node.files("images"), node.files("staging")), (2, 0));
}

fn conversion_permit(source: &Name, destination: &str, skip: Option<usize>) -> Permit {
    let target = Target::image(name(destination), ME);
    let origin = Target::image(source.clone(), ME);
    let pool = Target::storage(Name::default_storage(), ME, &nodes());
    let mut uses = vec![
        berth_auth::Use {
            privilege: Privilege::ImageRead,
            target: &target,
        },
        berth_auth::Use {
            privilege: Privilege::ImageRead,
            target: &origin,
        },
        berth_auth::Use {
            privilege: Privilege::ImageUse,
            target: &origin,
        },
        berth_auth::Use {
            privilege: Privilege::StorageUse,
            target: &pool,
        },
    ];
    if let Some(index) = skip {
        uses.remove(index);
    }
    let request = AccessRequest {
        op: "image.convert",
        privilege: Privilege::ImageImport,
        guest: GuestExposure::Never,
        principal: &user(0),
        target: &target,
        uses: &uses,
        demand: None,
        grant: None,
        manager: None,
    };
    with_policy(|context| authorize(context, &request)).unwrap()
}

fn conversion(image: &Image, format: ImageFormat) -> berth_api::ConvertImage {
    berth_api::ConvertImage {
        source: image.metadata.name.clone(),
        sha256: image.spec.sha256,
        format,
        storage: Name::default_storage(),
    }
}

#[tokio::test]
async fn a_conversion_with_the_wrong_virtual_size_is_never_published() {
    let mut node = Fixture::new().await;
    let raw = [1; 512];
    let upload = ImportImage {
        format: ImageFormat::Raw,
        ..upload(&raw)
    };
    let original = node.import_as(0, "linux", &raw, upload).await.unwrap();
    let files = node.files("images");
    Arc::get_mut(&mut node.service.0).unwrap().inspector = Box::new(FixedInspector(Ok(1024)));
    let request = conversion(&original, ImageFormat::Qcow2);
    let permit = conversion_permit(&request.source, "packed", None);
    let problem = node
        .service
        .convert_image(&permit, request, WriteOptions::default())
        .await
        .unwrap_err();
    assert!(problem.detail.contains("wrong size"));
    assert!(
        node.service
            .0
            .image_row(&name("packed"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!((node.files("staging"), node.files("images")), (0, files));
}

#[tokio::test]
async fn image_conversion_preserves_bytes_and_architecture_without_replacing_any_name() {
    let node = Fixture::new().await;
    let mut raw = vec![0; (4 << 20) + 512];
    raw[..512].fill(3);
    raw[4 << 20..].fill(7);
    let upload = ImportImage {
        format: ImageFormat::Raw,
        arch: Some(berth_types::Arch::Aarch64),
        ..upload(&raw)
    };
    let original = node.import_as(0, "linux", &raw, upload).await.unwrap();
    let request = conversion(&original, ImageFormat::Qcow2);
    let first = conversion_permit(&request.source, "packed", None);
    let pack = || {
        node.service
            .convert_image(&first, request.clone(), WriteOptions::default())
    };
    let (one, two) = tokio::join!(pack(), pack());
    let (packed, refused) = if one.is_ok() { (one, two) } else { (two, one) };
    let packed = packed.unwrap();
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);
    assert_eq!(packed.status.state, ImageState::Ready);
    assert_eq!(packed.spec.arch, original.spec.arch);
    assert_eq!(packed.spec.format, ImageFormat::Qcow2);
    assert!(packed.status.size < raw.len() as u64);
    assert_eq!(packed.status.virtual_size, raw.len() as u64);
    assert!(packed.spec.url.is_none());
    let second = conversion(&packed, ImageFormat::Raw);
    let existing = conversion_permit(&second.source, "linux", None);
    let error = node
        .service
        .convert_image(&existing, second.clone(), WriteOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, ProblemCode::Conflict);
    let back = conversion_permit(&second.source, "flat", None);
    let flat = node
        .service
        .convert_image(&back, second, WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(flat.spec, original.spec);
    assert_eq!(node.files("images"), 4);
    assert_eq!(node.files("staging"), 0);
}

#[tokio::test]
async fn conversion_checks_the_exact_source_and_pool_and_rejects_stale_requests() {
    let node = Fixture::new().await;
    let mut bytes = qcow2(1);
    qcow2::put(&mut bytes, 24, &512u64.to_be_bytes());
    let original = node.import("linux", &bytes).await.unwrap();
    let request = conversion(&original, ImageFormat::Raw);
    let convert = |permit: Permit, request: berth_api::ConvertImage| {
        let service = &node.service;
        async move {
            service
                .convert_image(&permit, request, WriteOptions::default())
                .await
                .unwrap_err()
                .code
        }
    };
    for index in 0..4 {
        let lacking = conversion_permit(&request.source, "flat", Some(index));
        assert_eq!(
            convert(lacking, request.clone()).await,
            ProblemCode::Forbidden
        );
    }
    let other = conversion_permit(&name("other"), "flat", None);
    assert_eq!(
        convert(other, request.clone()).await,
        ProblemCode::Forbidden
    );
    let full = conversion_permit(&request.source, "flat", None);
    let mut wrong = request.clone();
    wrong.storage = name("elsewhere");
    assert_eq!(convert(full.clone(), wrong).await, ProblemCode::Forbidden);
    let mut stale = request;
    stale.sha256 = Sha256::of(&[]);
    assert_eq!(convert(full, stale).await, ProblemCode::PinMismatch);
    assert_eq!(node.files("images"), 2);
    assert_eq!(node.files("staging"), 0);
}
