#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    io::Write,
    num::{NonZeroU64, NonZeroUsize},
    path::Path,
};

use roost_image_codec::worker_v1::policy;
#[cfg(target_os = "macos")]
use roost_image_codec::worker_v1::{REFUSED, Report};
use roost_sandbox::{
    InterpreterLimits, MemoryLimit, Requirements, RunError, Sandbox, SetupError, WorkerCommand,
    WorkerLimits,
};
#[cfg(target_os = "macos")]
use roost_types::Sha256;

#[cfg(target_os = "macos")]
#[path = "../src/broker/guest_tests/fixtures.rs"]
mod fixtures;

static GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest.wasm"));

fn start(args: &[&str], expanded: bool, max_stdout: u64) -> (WorkerCommand, Requirements) {
    let program = Path::new(env!("CARGO_BIN_EXE_roost-image-worker"));
    let limits = policy(expanded);
    let command = WorkerCommand::new(program, args.iter().copied()).unwrap();
    let requirements = Requirements {
        worker: WorkerLimits {
            cpu_seconds: limits.cpu_seconds.get(),
            memory: MemoryLimit::AddressSpaceHeadroom(limits.native_address_space_headroom.get()),
            interpreter: Some(InterpreterLimits {
                linear_memory_pages: limits.linear_memory_pages,
                fuel: limits.fuel,
            }),
        },
        wall_time: limits.wall_time,
        max_stdout,
    };
    (command, requirements)
}

fn source(bytes: &[u8]) -> File {
    let mut stage = tempfile::NamedTempFile::new().unwrap();
    stage.write_all(bytes).unwrap();
    File::open(stage.into_temp_path()).unwrap()
}

fn supported_host() -> bool {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return false;
    }
    let uname = std::process::Command::new("/usr/bin/uname")
        .arg("-r")
        .output()
        .unwrap();
    uname.status.success() && uname.stdout.starts_with(b"27.")
}

#[tokio::test]
async fn refuses_a_different_managed_policy_or_unsupported_host_before_ready() {
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (command, mut requirements) = start(&["--format", "raw"], false, 256);
    requirements.worker.interpreter.as_mut().unwrap().fuel = NonZeroU64::MIN;
    let result = sandbox
        .start(&command, source(&[0; 512]), requirements)
        .await;
    if supported_host() {
        assert!(matches!(
            result,
            Err(RunError::Setup(SetupError::InvalidLimits))
        ));
    } else {
        assert!(matches!(
            result,
            Err(RunError::Setup(SetupError::Unsupported))
        ));
    }
}

#[tokio::test]
async fn startup_requires_both_a_supported_host_and_an_embedded_guest() {
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (command, requirements) = start(&["--format", "raw"], false, 256);
    let result = sandbox
        .start(&command, source(&[0; 512]), requirements)
        .await;
    assert_eq!(result.is_ok(), supported_host() && !GUEST.is_empty());
    assert!(matches!(
        result,
        Ok(_) | Err(RunError::Setup(SetupError::Unsupported))
    ));
}

#[cfg(target_os = "macos")]
async fn run(
    sandbox: &Sandbox,
    args: &[&str],
    input: &[u8],
    expand: bool,
    max_stdout: u64,
) -> (Vec<u8>, i32) {
    let (command, requirements) = start(args, expand, max_stdout);
    let mut run = sandbox
        .start(&command, source(input), requirements)
        .await
        .expect("requires a build with ROOST_IMAGE_WORKER_GUEST and a Darwin 27 host");
    let mut output = Vec::new();
    let mut chunk = [0; 128];
    loop {
        let count = run.read(&mut chunk).await.unwrap();
        if count == 0 {
            break;
        }
        output.extend_from_slice(&chunk[..count]);
    }
    (output, run.finish().await.unwrap().code().unwrap())
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST and a Darwin 27 host; shows image.inspect image.expand on any"]
async fn approved_embedded_guest_reports_and_streams_after_ready() {
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let raw = [0; 512];
    let (json, code) = run(&sandbox, &["--format", "raw"], &raw, false, 256).await;
    assert_eq!(code, 0);
    assert_eq!(
        serde_json::from_slice::<Report>(&json).unwrap(),
        Report::Accepted { virtual_size: 512 }
    );
    let (json, code) = run(&sandbox, &["--format", "qcow2"], &raw, false, 256).await;
    assert_eq!(code, 0);
    assert!(matches!(
        serde_json::from_slice(&json),
        Ok(Report::Refused { .. })
    ));

    let qcow = fixtures::zeros();
    let digest = Sha256::of(&qcow).to_string();
    let args = [
        "--format",
        "qcow2",
        "--expand",
        &digest,
        "--raw-size",
        "512",
    ];
    let (stream, code) = run(&sandbox, &args, &qcow, true, 544).await;
    assert_eq!(code, 0);
    assert_eq!(stream.len(), 544);
    assert_eq!(&stream[..512], raw);
    assert_eq!(&stream[512..], Sha256::of(&raw).as_bytes());

    let args = [
        "--format",
        "qcow2",
        "--expand",
        &digest,
        "--raw-size",
        "1024",
    ];
    let (stream, code) = run(&sandbox, &args, &qcow, true, 1056).await;
    assert_eq!(code, i32::from(REFUSED));
    assert!(stream.is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST and a Darwin 27 host; shows image.expand on any"]
async fn compressed_guest_expansion_works_in_debug_builds() {
    let (qcow, disk) = fixtures::compressed();
    let digest = Sha256::of(&qcow).to_string();
    let size = disk.len().to_string();
    let args = [
        "--format",
        "qcow2",
        "--expand",
        &digest,
        "--raw-size",
        &size,
    ];
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (stream, code) = run(&sandbox, &args, &qcow, true, disk.len() as u64 + 32).await;
    assert_eq!(code, 0);
    let (raw, trailer) = stream.split_at(disk.len());
    assert!(raw == disk);
    assert_eq!(trailer, Sha256::of(&disk).as_bytes());
}
