//! What berth reads of images, and what it writes for guests.
//! fixtures: xorriso
#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    io::{Read, Write},
    process::{Command, Output, Stdio},
    time::Duration,
};

use berth_api::{
    CreateVm, DeleteVmQuery, NoBody, NoPath, NoQuery, OpState, Operation, PlanReply, PlanRequest,
    Problem, ProjectQuery, Vm, VmPath, ops,
};
use berth_client::Client;
use berth_e2e::{Instance, InstanceOptions, bin, fixture};
use berth_types::{Labels, Name, VmRef};
use serde_json::json;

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

/// The child process that berthd reads headers in.
fn inspect(image: &[u8]) -> Output {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(image).unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    Command::new(bin("berthd"))
        .args(["inspect-image", "--format", "qcow2"])
        .env_clear()
        .stdin(Stdio::from(file))
        .output()
        .unwrap()
}

#[test]
#[ignore = "e2e"]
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

async fn start(fake: bool) -> (Instance, Client) {
    let options = InstanceOptions {
        fake,
        ..InstanceOptions::default()
    };
    let node = Instance::start(options).await.unwrap();
    let client = node.client().await.unwrap();
    (node, client)
}

fn create(vm: &str, spec: serde_json::Value, plan: &PlanReply) -> CreateVm {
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

/// Where the first volume descriptor of ISO 9660 has its name.
const ISO_ID: std::ops::Range<usize> = 0x8001..0x8006;

#[tokio::test]
#[ignore = "e2e"]
async fn other_programs_can_read_the_seed() {
    let (node, client) = start(true).await;
    let spec = json!({
        "memory": { "mib": 512 },
        "disks": { "data": { "source": "blank", "size": 1, "bootOrder": 1 } },
        "cloudInit": { "hostname": "berth-test", "userData": "#cloud-config\n{}\n" },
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
    assert!(content("meta-data").contains("berth-test"));
    delete_vm(&client, &vm, false).await;
}
