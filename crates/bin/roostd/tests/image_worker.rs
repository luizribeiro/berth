#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    io::{Seek as _, Write as _},
    num::NonZeroUsize,
    process::{Command, Stdio},
    time::Duration,
};

use roost_sandbox::{
    MemoryLimit, Requirements, RunError, Sandbox, SetupError, WorkerCommand, WorkerLimits,
};
use roost_storage::inspect::ImageInspector;
use roost_types::Sha256;

const ROOSTD: &str = env!("CARGO_BIN_EXE_roostd");

fn requirements(cpu_seconds: u64) -> Requirements {
    Requirements {
        worker: WorkerLimits {
            cpu_seconds,
            memory: MemoryLimit::DataBytes(64 << 20),
            interpreter: None,
        },
        wall_time: Duration::from_secs(10),
        max_stdout: 4096,
    }
}

#[tokio::test]
async fn the_image_worker_passes_the_startup_probe() {
    let inspector = ImageInspector::probe(Ok(ROOSTD.into())).await;
    assert!(inspector.available());
}

#[tokio::test]
async fn managed_arguments_cannot_raise_the_inspection_limits() {
    let mut raw = tempfile::NamedTempFile::new().unwrap();
    raw.write_all(&[0; 512]).unwrap();
    let command = WorkerCommand::new(ROOSTD, ["inspect-image", "--format", "raw"]).unwrap();
    let result = Sandbox::new(NonZeroUsize::MIN)
        .start(&command, File::open(raw.path()).unwrap(), requirements(6))
        .await;
    assert!(matches!(
        result,
        Err(RunError::Setup(SetupError::InvalidLimits))
    ));
}

#[tokio::test]
async fn a_managed_expansion_refuses_another_raw_size() {
    let mut image = [0u8; 2048];
    let fields: [(usize, &[u8]); 12] = [
        (0, b"QFI\xfb"),
        (4, &3u32.to_be_bytes()),
        (20, &9u32.to_be_bytes()),
        (24, &512u64.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &512u64.to_be_bytes()),
        (48, &1024u64.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
        (1024, &1536u64.to_be_bytes()),
        (1536, &[0, 1, 0, 1, 0, 1, 0, 1]),
    ];
    for (at, bytes) in fields {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let mut source = tempfile::NamedTempFile::new().unwrap();
    source.write_all(&image).unwrap();
    let digest = Sha256::of(&image).to_string();
    let sandbox = Sandbox::new(NonZeroUsize::MIN);
    for (size, code, length) in [("512", 0, 544), ("1024", 3, 0)] {
        let args = [
            "inspect-image",
            "--format",
            "qcow2",
            "--expand",
            &digest,
            "--raw-size",
            size,
        ];
        let command = WorkerCommand::new(ROOSTD, args).unwrap();
        let input = File::open(source.path()).unwrap();
        let mut run = sandbox
            .start(&command, input, requirements(1800))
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
        let status = run.finish().await.unwrap();
        assert_eq!((status.code(), output.len()), (Some(code), length));
    }
}

#[test]
fn direct_inspection_keeps_the_json_output() {
    let mut raw = tempfile::tempfile().unwrap();
    raw.write_all(&[0; 512]).unwrap();
    raw.rewind().unwrap();
    let output = Command::new(ROOSTD)
        .args(["inspect-image", "--format", "raw"])
        .env_clear()
        .stdin(Stdio::from(raw))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, br#"{"accepted":{"virtualSize":512}}"#);
}
