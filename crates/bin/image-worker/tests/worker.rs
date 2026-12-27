#![cfg(feature = "wasmi-image-worker")]
#![allow(clippy::unwrap_used)]

use std::{fs::File, io::Write, num::NonZeroUsize, path::Path};

use berth_image_codec::worker_v1::policy;
#[cfg(berth_image_worker_guest)]
use berth_image_codec::worker_v1::{REFUSED, Report};
use berth_sandbox::{
    InterpretedLimits, InterpretedRequirements, MemoryLimit, RunError, Sandbox, SetupError,
    WorkerCommand,
};
#[cfg(berth_image_worker_guest)]
use berth_types::Sha256;

fn start(
    args: &[&str],
    expanded: bool,
    max_stdout: u64,
) -> (WorkerCommand, InterpretedRequirements) {
    let program = Path::new(env!("CARGO_BIN_EXE_berth-image-worker"));
    let limits = policy(expanded);
    let command = WorkerCommand::new(program, args.iter().copied()).unwrap();
    let requirements = InterpretedRequirements {
        worker: InterpretedLimits {
            cpu_seconds: limits.cpu_seconds,
            native_memory: MemoryLimit::for_interpreted_host(
                limits.linux_data_bytes,
                limits.native_address_space_headroom,
            ),
            linear_memory_pages: limits.linear_memory_pages,
            fuel: limits.fuel,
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
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        let uname = std::process::Command::new("/usr/bin/uname")
            .arg("-r")
            .output()
            .unwrap();
        return uname.status.success() && uname.stdout.starts_with(b"27.");
    }
    cfg!(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}

#[tokio::test]
async fn refuses_a_different_managed_policy_or_unsupported_host_before_ready() {
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (command, mut requirements) = start(&["--format", "raw"], false, 256);
    requirements.worker.fuel = requirements.worker.fuel.checked_add(1).unwrap();
    let result = sandbox
        .start_interpreted(&command, source(&[0; 512]), requirements)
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

#[cfg(not(berth_image_worker_guest))]
#[tokio::test]
async fn missing_embedded_guest_refuses_setup() {
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (command, requirements) = start(&["--format", "raw"], false, 256);
    assert!(matches!(
        sandbox
            .start_interpreted(&command, source(&[0; 512]), requirements)
            .await,
        Err(RunError::Setup(SetupError::Unsupported))
    ));
}

#[cfg(berth_image_worker_guest)]
async fn run(
    sandbox: &Sandbox,
    args: &[&str],
    input: &[u8],
    expand: bool,
    max_stdout: u64,
) -> (Vec<u8>, i32) {
    let (command, requirements) = start(args, expand, max_stdout);
    let mut run = sandbox
        .start_interpreted(&command, source(input), requirements)
        .await
        .unwrap();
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

#[cfg(berth_image_worker_guest)]
#[tokio::test]
async fn approved_embedded_guest_reports_and_streams_after_ready() {
    if !supported_host() {
        return;
    }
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

    let mut qcow = [0; 2048];
    for (offset, bytes) in [
        (0, berth_image_codec::MAGIC),
        (4, &3u32.to_be_bytes()),
        (20, &9u32.to_be_bytes()),
        (24, &512u64.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &1536u64.to_be_bytes()),
        (48, &512u64.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
    ] {
        qcow[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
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

#[cfg(berth_image_worker_guest)]
#[tokio::test]
async fn compressed_guest_expansion_works_in_debug_builds() {
    if !supported_host() {
        return;
    }
    const CLUSTER: usize = 64 << 10;
    const RAW_BYTES: usize = 8 << 20;
    const TABLE: usize = 2 * CLUSTER;
    const DATA: usize = 4 * CLUSTER;
    let packed = miniz_oxide::deflate::compress_to_vec(&vec![0x42; CLUSTER], 6);
    assert!(packed.len() <= 512);

    let mut qcow = vec![0; DATA + 512];
    for (offset, bytes) in [
        (0, berth_image_codec::MAGIC),
        (4, &3u32.to_be_bytes()),
        (20, &16u32.to_be_bytes()),
        (24, &(RAW_BYTES as u64).to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &(CLUSTER as u64).to_be_bytes()),
        (48, &(3 * CLUSTER as u64).to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
        (CLUSTER, &(TABLE as u64).to_be_bytes()),
        (DATA, packed.as_slice()),
    ] {
        qcow[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
    let entry = ((1u64 << 62) | DATA as u64).to_be_bytes();
    for slot in qcow[TABLE..TABLE + 8 * (RAW_BYTES / CLUSTER)]
        .as_chunks_mut::<8>()
        .0
    {
        *slot = entry;
    }

    let digest = Sha256::of(&qcow).to_string();
    let size = RAW_BYTES.to_string();
    let args = [
        "--format",
        "qcow2",
        "--expand",
        &digest,
        "--raw-size",
        &size,
    ];
    let output_bytes = (RAW_BYTES + 32) as u64;
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    let (stream, code) = run(&sandbox, &args, &qcow, true, output_bytes).await;
    assert_eq!(code, 0);
    assert_eq!(stream.len() as u64, output_bytes);
    assert!(stream[..RAW_BYTES].iter().all(|&byte| byte == 0x42));
    assert_eq!(
        &stream[RAW_BYTES..],
        Sha256::of(&stream[..RAW_BYTES]).as_bytes()
    );
}
