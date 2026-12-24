use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use berth_api::{Image, ImageSpec, ImageState};
use berth_privd_proto::{CoreRequest, VolumeOp};
use berth_service::{ImageSource, ImportImage};
use berth_spec::ImageRef;
use berth_types::{GiB, ImageFormat, Sha256, VolumeId};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use super::*;
use crate::qcow2::tests as qcow2;

const DAY: u64 = 24 * 3_600_000;

impl Fixture {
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

fn spec(content: &[u8]) -> ImageSpec {
    ImageSpec {
        url: None,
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

    let refused = node.put(1, "mine", spec(&content)).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::Conflict);

    // But whoever has the content may name it, and so may who can use it already.
    let own = node.import_as(1, "mine", &content, upload(&content)).await;
    assert_eq!(own.unwrap().status.state, ImageState::Ready);
    lock(&node.world.rights).push((Privilege::ImageUse, ScopePath::Image(name("mine"))));
    let other = node.put(1, "other", spec(&content)).await.unwrap();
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

    let elsewhere = [ImageSource::Node(ME)];
    let (image, pool) = ("debian".parse().unwrap(), Name::default_storage());
    let asked = node
        .service
        .ensure_image(&image, Sha256::of(&old), &pool, &elsewhere)
        .await;
    assert_eq!(asked.unwrap_err().code, ProblemCode::NotImplemented);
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
async fn an_image_goes_with_its_last_name_unless_it_is_used() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    node.import("debian", &content).await.unwrap();
    node.put(0, "alias", spec(&content)).await.unwrap();

    node.add_vm(NOW, json!({ "root": { "source": { "image": "alias" } } }));
    let used = node.delete("alias").await.unwrap_err();
    assert_eq!(used.code, ProblemCode::Conflict);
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
    node.put(0, "alias", spec(&content)).await.unwrap();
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
    assert_eq!(sweep_after(2).await, 2);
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
        let (put, deleted) =
            tokio::join!(node.put(0, "alias", spec(&content)), node.delete("debian"),);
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
async fn writes_keep_to_their_conditions() {
    let node = Fixture::new().await;
    let content = qcow2(1);
    let as_nix = WriteOptions {
        manager: Some(name("nix")),
        ..WriteOptions::default()
    };
    let dry = WriteOptions {
        dry_run: true,
        ..WriteOptions::default()
    };
    let put = async |options: &WriteOptions| {
        let put = node.put_with(0, "debian", spec(&content), options.clone());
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
    let (changed, adopted) = put(&adopt).await.unwrap();
    assert!(changed);
    assert_eq!(adopted.metadata.managed_by, Some(name("nix")));
    assert_eq!(adopted.metadata.generation, first.metadata.generation);
    assert!(!put(&as_nix).await.unwrap().0);

    assert_eq!(
        put(&WriteOptions::default()).await,
        Err(ProblemCode::ManagedByOther)
    );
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
