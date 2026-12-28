//! Images from their upload to the guest that boots from them.
//! fixtures: alpine-cloud-image debian-cloud-image xorriso
#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    io::{Cursor, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

use roost_api::{
    ConvertImage, CreateVm, DeleteQuery, DeleteVmQuery, Image, ImagePath, ImageState, ImportQuery,
    List, ListQuery, NoBody, NoPath, NoQuery, OpState, Operation, PlanReply, PlanRequest, Problem,
    ProblemCode, ProjectQuery, Vm, VmPath, Volume, ops,
};
use roost_client::{Client, ClientError, Upload};
use roost_e2e::{Instance, InstanceOptions, Target, bin, fixture};
use roost_types::{ImageFormat, Labels, Name, Sha256, VmId, VmRef};
use serde_json::json;
use tokio::time::sleep;

const PATIENCE: Duration = Duration::from_secs(120);

fn name(name: &str) -> Name {
    name.parse().unwrap()
}

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// An empty disk of 10 GiB, as `qemu-img create` writes it. Images with another `n` have another
/// digest.
fn qcow2(n: u8) -> Vec<u8> {
    let mut image = vec![0; 4 << 16];
    put(&mut image, 0, b"QFI\xfb");
    put(&mut image, 4, &3u32.to_be_bytes());
    put(&mut image, 20, &16u32.to_be_bytes());
    put(&mut image, 24, &(10u64 << 30).to_be_bytes());
    put(&mut image, 36, &20u32.to_be_bytes());
    put(&mut image, 40, &(3u64 << 16).to_be_bytes());
    put(&mut image, 48, &(1u64 << 16).to_be_bytes());
    put(&mut image, 56, &1u32.to_be_bytes());
    put(&mut image, 96, &4u32.to_be_bytes());
    put(&mut image, 100, &112u32.to_be_bytes());
    // Unused space at the end of the last cluster.
    put(&mut image, (4 << 16) - 1, &[n]);
    image
}

/// Images that would make QEMU open something else, or that it cannot be trusted with.
fn hostile() -> Vec<(&'static str, Vec<u8>)> {
    let with = |changes: &[(usize, &[u8])]| {
        let mut image = qcow2(0);
        for (at, bytes) in changes {
            put(&mut image, *at, bytes);
        }
        image
    };
    let backing: &[(usize, &[u8])] = &[
        (8, &200u64.to_be_bytes()),
        (16, &11u32.to_be_bytes()),
        (200, b"/etc/passwd"),
    ];
    vec![
        ("backing file", with(backing)),
        ("data file", with(&[(72, &4u64.to_be_bytes())])),
        (
            "unknown feature",
            with(&[(72, &(1u64 << 40).to_be_bytes())]),
        ),
        ("encryption", with(&[(32, &2u32.to_be_bytes())])),
        ("absurd size", with(&[(24, &(1u64 << 60).to_be_bytes())])),
        ("absurd table", with(&[(36, &u32::MAX.to_be_bytes())])),
        ("old version", with(&[(4, &2u32.to_be_bytes())])),
        ("another format", vec![0; 4 << 16]),
        ("half a header", qcow2(0)[..64].to_vec()),
    ]
}

/// The child process that roostd reads headers in.
fn inspect(image: &[u8]) -> Output {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(image).unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    Command::new(bin("roostd"))
        .args(["inspect-image", "--format", "qcow2"])
        .env_clear()
        .stdin(Stdio::from(file))
        .output()
        .unwrap()
}

#[test]
#[ignore = "e2e; shows image.inspect on any; refuses image.inspect on any"]
fn the_inspector_refuses_hostile_headers() {
    let fine = inspect(&qcow2(0));
    assert!(fine.status.success(), "{fine:?}");
    let report = String::from_utf8(fine.stdout).unwrap();
    assert!(report.contains("accepted"), "{report}");
    for (what, image) in hostile() {
        let refused = inspect(&image);
        assert!(refused.status.success(), "{what}: {refused:?}");
        let report = String::from_utf8(refused.stdout).unwrap();
        assert!(report.contains("refused"), "{what}: {report}");
    }
}

async fn start(target: Target) -> (Instance, Client) {
    let options = InstanceOptions {
        target,
        ..InstanceOptions::default()
    };
    let node = Instance::start(options).await.unwrap();
    let client = node.client().await.unwrap();
    (node, client)
}

fn image_path(image: &str) -> ImagePath {
    ImagePath { image: name(image) }
}

fn query(sha256: Sha256) -> ImportQuery {
    ImportQuery {
        sha256: Some(sha256),
        format: Some(ImageFormat::Qcow2),
        ..ImportQuery::default()
    }
}

async fn import(client: &Client, image: &str, content: &[u8]) -> Result<Image, ClientError> {
    let upload = Upload::new(Cursor::new(content.to_vec())).await.unwrap();
    let query = query(upload.sha256());
    let path = image_path(image);
    client.upload(&ops::IMAGE_IMPORT, path, query, upload).await
}

async fn delete(client: &Client, image: &str) -> Result<(), ClientError> {
    let (path, query) = (image_path(image), DeleteQuery::default());
    client.call(&ops::IMAGE_DELETE, path, query, NoBody).await?;
    Ok(())
}

async fn images(client: &Client) -> Vec<Image> {
    let query = ListQuery::default();
    let list: List<Image> = client
        .call(&ops::IMAGE_LIST, NoPath {}, query, NoBody)
        .await
        .unwrap();
    list.items
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, ClientError>, code: ProblemCode) -> Problem {
    let error = result.unwrap_err();
    let problem = error.problem().unwrap_or_else(|| panic!("{error}"));
    assert_eq!(problem.code, code, "{problem}");
    problem.clone()
}

/// A failed import must not leave a name, nor bytes that count against the disk.
async fn nothing_is_left(node: &Instance, client: &Client) {
    assert_eq!(images(client).await, []);
    let pool = node.state_dir().join("pools/default");
    for part in ["staging", "images"] {
        let mut entries = pool.join(part).read_dir().unwrap();
        assert!(entries.next().is_none(), "{part} is not empty");
    }
}

#[tokio::test]
#[ignore = "e2e; refuses image.import on fake-x86_64"]
async fn an_image_with_the_wrong_digest_is_refused() {
    let (node, client) = start(Target::Fake).await;
    let content = qcow2(0);
    let upload = Upload::new(Cursor::new(content.clone())).await.unwrap();
    let query = query(Sha256::of(b"something else"));
    let path = image_path("debian");
    let reply = client.upload(&ops::IMAGE_IMPORT, path, query, upload).await;
    refused(reply, ProblemCode::Unprocessable);

    let upload = Upload::new(Cursor::new(content)).await.unwrap();
    let path = image_path("debian");
    let query = ImportQuery {
        format: Some(ImageFormat::Qcow2),
        ..ImportQuery::default()
    };
    let reply = client.upload(&ops::IMAGE_IMPORT, path, query, upload).await;
    let problem = refused(reply, ProblemCode::Unprocessable);
    assert_eq!(problem.fields[0].path, "sha256");
    nothing_is_left(&node, &client).await;
}

async fn until_staged(staging: &Path, wanted: bool) {
    for _ in 0..2000 {
        if staging.read_dir().unwrap().next().is_some() == wanted {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
    panic!("the upload is not where it should be");
}

#[tokio::test]
#[ignore = "e2e; shows image.import on fake-x86_64"]
async fn an_upload_that_breaks_off_leaves_nothing() {
    let (node, client) = start(Target::Fake).await;
    let content = qcow2(0);
    let head = format!(
        "POST /v1/images/debian/content?sha256={}&format=qcow2 HTTP/1.1\r\n\
         host: roost\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\n\r\n",
        Sha256::of(&content),
        content.len(),
    );
    let mut stream = UnixStream::connect(node.api_socket()).unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&content[..content.len() / 2]).unwrap();
    let staging = node.state_dir().join("pools/default/staging");
    // Otherwise the rest of this test would only show that nothing had begun.
    until_staged(&staging, true).await;
    drop(stream);
    until_staged(&staging, false).await;
    nothing_is_left(&node, &client).await;

    // Nothing is locked either.
    let image = import(&client, "debian", &content).await.unwrap();
    assert_eq!(image.status.state, ImageState::Ready);
}

#[tokio::test]
#[ignore = "e2e; refuses image.import on fake-x86_64"]
async fn hostile_images_are_refused() {
    let (node, client) = start(Target::Fake).await;
    for (what, image) in hostile() {
        let problem = refused(
            import(&client, "hostile", &image).await,
            ProblemCode::Unprocessable,
        );
        assert!(!problem.detail.is_empty(), "{what}");
    }
    nothing_is_left(&node, &client).await;
}

#[tokio::test]
#[ignore = "e2e; shows image.import image.convert image.export storage.import-raw storage.convert storage.export on fake-x86_64"]
async fn a_sparse_raw_image_round_trips_through_qcow2() {
    const CLUSTER: usize = 1 << 18;
    let mut raw = vec![0; 4 * CLUSTER + 512];
    put(&mut raw, (1 << 16) - 2, b"header");
    put(&mut raw, CLUSTER - 3, b"boundary");
    raw[4 * CLUSTER + 500..].copy_from_slice(b"end of image");

    let (_node, client) = start(Target::Fake).await;
    let upload = Upload::new(Cursor::new(raw.clone())).await.unwrap();
    let query = ImportQuery {
        format: Some(ImageFormat::Raw),
        ..query(upload.sha256())
    };
    let original = client
        .upload(&ops::IMAGE_IMPORT, image_path("original"), query, upload)
        .await
        .unwrap();

    let convert = async |source: &Image, destination: &str, format| {
        let request = ConvertImage {
            source: source.metadata.name.clone(),
            sha256: source.spec.sha256,
            format,
            storage: Name::default_storage(),
        };
        client
            .call(
                &ops::IMAGE_CONVERT,
                image_path(destination),
                NoQuery {},
                request,
            )
            .await
            .unwrap()
    };
    let packed = convert(&original, "packed", ImageFormat::Qcow2).await;
    assert_eq!(packed.spec.format, ImageFormat::Qcow2);
    assert_eq!(packed.status.virtual_size, raw.len() as u64);
    let unpacked = convert(&packed, "unpacked", ImageFormat::Raw).await;
    assert_eq!(unpacked.spec, original.spec);

    let directory = tempfile::tempdir().unwrap();
    let exported = directory.path().join("unpacked.raw");
    client.export_image(&unpacked, &exported).await.unwrap();
    assert!(
        std::fs::read(exported).unwrap() == raw,
        "round trip changed the RAW bytes"
    );
}

fn create(vm: &str, mut spec: serde_json::Value, plan: &PlanReply) -> CreateVm {
    // Every test here deletes what it made.
    spec["protected"] = false.into();
    CreateVm {
        id: None,
        name: name(vm),
        project: Name::default_project(),
        labels: Labels::default(),
        spec: serde_json::from_value(spec).unwrap(),
        pins: plan.pins.clone(),
    }
}

async fn plan(client: &Client, spec: &serde_json::Value) -> PlanReply {
    let request = PlanRequest {
        id: None,
        project: Name::default_project(),
        spec: serde_json::from_value(spec.clone()).unwrap(),
    };
    client
        .call(&ops::PLACEMENT_PLAN, NoPath {}, NoQuery {}, request)
        .await
        .unwrap()
}

/// The new VM, or why there is none: at once, or when the operation got that far.
async fn run(client: &Client, create: CreateVm) -> Result<Vm, Problem> {
    let created = client.call(&ops::VM_CREATE, NoPath {}, NoQuery {}, create);
    let created = created.await.map_err(|error| match error.problem() {
        Some(problem) => problem.clone(),
        None => panic!("{error}"),
    })?;
    finish(client, &created.operation).await?;
    let path = VmPath {
        vm: VmRef::Id(created.vm.metadata.id.parse().unwrap()),
    };
    let query = ProjectQuery::default();
    let vm = client.call(&ops::VM_GET, path, query, NoBody).await;
    Ok(vm.unwrap())
}

async fn finish(client: &Client, operation: &Operation) -> Result<(), Problem> {
    let done = client.wait(operation, PATIENCE).await.unwrap();
    match done.error {
        Some(problem) => Err(problem),
        None => {
            assert_eq!(done.state, OpState::Succeeded);
            Ok(())
        }
    }
}

async fn delete_vm(client: &Client, vm: &Vm, keep_volumes: bool) {
    let path = VmPath {
        vm: VmRef::Id(vm.metadata.id.parse().unwrap()),
    };
    let query = DeleteVmQuery {
        force: true,
        keep_volumes,
        ..DeleteVmQuery::default()
    };
    let operation = client.call(&ops::VM_DELETE, path, query, NoBody).await;
    finish(client, &operation.unwrap()).await.unwrap();
}

fn disk() -> serde_json::Value {
    json!({
        "memory": { "mib": 512 },
        "disks": { "root": { "source": { "image": "debian" }, "bootOrder": 1 } },
    })
}

#[tokio::test]
#[ignore = "e2e; shows placement.plan vm.create on fake-x86_64; refuses vm.create on fake-x86_64"]
async fn a_name_that_moved_after_the_plan_is_not_used() {
    let (_node, client) = start(Target::Fake).await;
    let (old, new) = (qcow2(1), qcow2(2));
    import(&client, "debian", &old).await.unwrap();
    let planned = plan(&client, &disk()).await;
    assert_eq!(planned.pins[&name("debian")], Sha256::of(&old));
    import(&client, "debian", &new).await.unwrap();

    let refused = run(&client, create("web", disk(), &planned)).await;
    assert_eq!(refused.unwrap_err().code, ProblemCode::PinMismatch);
    let vms = client.call(&ops::VM_LIST, NoPath {}, ListQuery::default(), NoBody);
    assert_eq!(vms.await.unwrap().items, []);

    let planned = plan(&client, &disk()).await;
    assert_eq!(planned.pins[&name("debian")], Sha256::of(&new));
    run(&client, create("web", disk(), &planned)).await.unwrap();
}

#[tokio::test]
#[ignore = "e2e; shows image.list image.delete on fake-x86_64; refuses image.delete on fake-x86_64"]
async fn an_image_stays_while_a_vm_uses_it() {
    let (node, client) = start(Target::Fake).await;
    import(&client, "debian", &qcow2(0)).await.unwrap();
    let planned = plan(&client, &disk()).await;
    let vm = run(&client, create("web", disk(), &planned)).await.unwrap();
    let id: VmId = vm.metadata.id.parse().unwrap();
    assert_eq!(images(&client).await[0].status.used_by, [id]);
    refused(delete(&client, "debian").await, ProblemCode::Conflict);

    delete_vm(&client, &vm, false).await;
    delete(&client, "debian").await.unwrap();
    nothing_is_left(&node, &client).await;
}

#[tokio::test]
#[ignore = "e2e; shows volume.list vm.create vm.delete storage.overlay on fake-x86_64; refuses image.delete on fake-x86_64"]
async fn disks_can_outlive_their_vm() {
    let (_node, client) = start(Target::Fake).await;
    import(&client, "debian", &qcow2(0)).await.unwrap();
    let mut spec = disk();
    spec["disks"]["data"] = json!({ "source": "blank", "size": 1 });
    let planned = plan(&client, &spec).await;
    let vm = run(&client, create("web", spec, &planned)).await.unwrap();
    delete_vm(&client, &vm, true).await;

    let kept = volumes(&client).await;
    let mut sizes: Vec<_> = kept.iter().map(|volume| volume.spec.size.0).collect();
    sizes.sort_unstable();
    assert_eq!(sizes, [1, 10]);
    for volume in &kept {
        assert_eq!(volume.status.attached_to, None);
    }
    // One of them is an overlay, so it needs the image although no VM does.
    refused(delete(&client, "debian").await, ProblemCode::Conflict);

    let disks: serde_json::Map<_, _> = kept
        .iter()
        .enumerate()
        .map(|(n, volume)| {
            let disk = json!({ "source": { "volume": volume.metadata.name } });
            (format!("old{n}"), disk)
        })
        .collect();
    let spec = json!({ "memory": { "mib": 512 }, "disks": disks });
    let planned = plan(&client, &spec).await;
    let vm = run(&client, create("rescue", spec, &planned))
        .await
        .unwrap();
    let id = Some(vm.metadata.id.parse().unwrap());
    for volume in volumes(&client).await {
        assert_eq!(volume.status.attached_to, id);
    }
    delete_vm(&client, &vm, false).await;
    // Volumes that existed before the VM are not the VM's to delete.
    assert_eq!(volumes(&client).await.len(), 2);
}

async fn volumes(client: &Client) -> Vec<Volume> {
    let query = ListQuery::default();
    let volumes = client.call(&ops::VOLUME_LIST, NoPath {}, query, NoBody);
    volumes.await.unwrap().items
}

/// Where the first volume descriptor of ISO 9660 has its name.
const ISO_ID: std::ops::Range<usize> = 0x8001..0x8006;

#[tokio::test]
#[ignore = "e2e; shows boot.cloud-init on fake-x86_64 when xorriso"]
async fn other_programs_can_read_the_seed() {
    let (node, client) = start(Target::Fake).await;
    let spec = json!({
        "memory": { "mib": 512 },
        "disks": { "data": { "source": "blank", "size": 1, "bootOrder": 1 } },
        "cloudInit": { "hostname": "roost-test", "userData": "#cloud-config\n{}\n" },
    });
    let planned = plan(&client, &spec).await;
    let vm = run(&client, create("web", spec, &planned)).await.unwrap();

    let volumes = node.state_dir().join("pools/default/volumes");
    let seed = volumes.read_dir().unwrap().find_map(|file| {
        let path = file.unwrap().path();
        let mut start = [0; ISO_ID.end];
        File::open(&path).unwrap().read_exact(&mut start).ok()?;
        (start[ISO_ID] == *b"CD001").then_some(path)
    });
    let out = tempfile::tempdir().unwrap();
    let files = out.path().join("files");
    let read = Command::new(fixture("xorriso").join("bin/xorriso"))
        .args(["-abort_on", "WARNING", "-osirrox", "on", "-indev"])
        .arg(seed.expect("the VM has a seed"))
        .args(["-pvd_info", "-extract", "/"])
        .arg(&files)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&read.stderr) + String::from_utf8_lossy(&read.stdout);
    assert!(read.status.success(), "{said}");
    assert!(said.contains("Volume Id    : cidata"), "{said}");
    let content = |name: &str| std::fs::read_to_string(files.join(name)).unwrap();
    assert_eq!(content("user-data"), "#cloud-config\n{}\n");
    assert!(content("meta-data").contains("roost-test"));
    delete_vm(&client, &vm, false).await;
}

fn ssh(key: &Path, port: u16, user: &str, command: &str) -> Output {
    Command::new("ssh")
        .args(["-F", "/dev/null", "-o", "IdentitiesOnly=yes"])
        .args(["-o", "IdentityAgent=none"])
        .args(["-o", "StrictHostKeyChecking=no"])
        .args(["-o", "UserKnownHostsFile=/dev/null"])
        .args(["-o", "ConnectTimeout=3", "-o", "BatchMode=yes"])
        .args(["-o", "LogLevel=ERROR", "-i"])
        .arg(key)
        .args(["-p", &port.to_string(), "-l", user, "127.0.0.1", command])
        .output()
        .unwrap()
}

/// Boots a guest from an image, and logs in with a new key as soon as it lets somebody in. `asked` is
/// the user that the spec names, and `user` the one to log in as. Returns what the commands said.
async fn log_in(
    fixture_name: &str,
    asked: Option<&str>,
    user: &str,
    commands: &[&str],
) -> Vec<String> {
    let (_node, client) = start(Target::Qemu).await;
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("id");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "roost-test", "-f"])
        .arg(&key)
        .status();
    assert!(made.unwrap().success());
    let mut public = String::new();
    let mut file = File::open(key.with_extension("pub")).unwrap();
    file.read_to_string(&mut public).unwrap();

    let image = tokio::fs::File::open(fixture(fixture_name)).await;
    let upload = Upload::new(image.unwrap()).await.unwrap();
    let (path, query) = (image_path("system"), query(upload.sha256()));
    let image = client.upload(&ops::IMAGE_IMPORT, path, query, upload).await;
    assert_eq!(image.unwrap().status.state, ImageState::Ready);

    let mut spec = json!({
        "cpu": { "vcpus": 2 },
        "memory": { "mib": 1024 },
        "disks": { "root": { "source": { "image": "system" }, "size": 8 } },
        "nics": { "lan": { "forwards": { "ssh": { "guestPort": 22 } } } },
        "cloudInit": { "hostname": "roost-test", "sshAuthorizedKeys": [public.trim()] },
    });
    if let Some(asked) = asked {
        spec["cloudInit"]["user"] = json!(asked);
    }
    let planned = plan(&client, &spec).await;
    let vm = run(&client, create("web", spec, &planned)).await.unwrap();
    let forward = vm.status.forwards.iter().find(|it| it.guest_port == 22);
    let port = forward.unwrap().host.port();

    let mut last = ssh(&key, port, user, "true");
    for _ in 0..90 {
        if last.status.success() {
            break;
        }
        sleep(Duration::from_secs(1)).await;
        last = ssh(&key, port, user, "true");
    }
    assert!(last.status.success(), "{last:?}");
    let answers = commands.iter().map(|command| {
        let said = ssh(&key, port, user, command);
        assert!(said.status.success(), "{command}: {said:?}");
        String::from_utf8(said.stdout).unwrap().trim().to_owned()
    });
    let answers = answers.collect();
    delete_vm(&client, &vm, false).await;
    answers
}

const DISK_SIZE: &str = "lsblk --bytes --nodeps --noheadings -o SIZE /dev/vda";

#[tokio::test]
#[ignore = "e2e; shows image.import storage.import-qcow2 boot.cloud-init net.forward net.port-auto net.ssh on kvm-x86_64"]
async fn a_debian_guest_lets_in_the_key_it_was_given() {
    let commands = ["hostname", DISK_SIZE];
    let answers = log_in("debian-cloud-image", None, "debian", &commands).await;
    // The disk grew to what the spec says.
    assert_eq!(answers, ["roost-test", &(8u64 << 30).to_string()]);
}

#[tokio::test]
#[ignore = "e2e; shows boot.cloud-init net.forward net.port-auto net.ssh on kvm-x86_64"]
async fn the_user_of_a_debian_guest_has_bash_and_may_become_root() {
    let commands = ["echo $SHELL", "sudo -n id -u"];
    let answers = log_in("debian-cloud-image", Some("luca"), "luca", &commands).await;
    assert_eq!(answers, ["/bin/bash", "0"]);
}

#[tokio::test]
#[ignore = "e2e; shows boot.cloud-init net.forward net.port-auto net.ssh on kvm-x86_64"]
async fn the_user_of_a_guest_without_bash_and_sudo_can_log_in_and_become_root() {
    let commands = ["echo $SHELL", "doas -n id -u"];
    let answers = log_in("alpine-cloud-image", Some("luca"), "luca", &commands).await;
    assert_eq!(answers, ["/bin/ash", "0"]);
}
