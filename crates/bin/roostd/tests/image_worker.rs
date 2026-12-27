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
#[cfg(not(feature = "wasmi-image-worker"))]
use roost_storage::inspect::ImageInspector;

const ROOSTD: &str = env!("CARGO_BIN_EXE_roostd");

#[cfg(not(feature = "wasmi-image-worker"))]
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
        .start(
            &command,
            File::open(raw.path()).unwrap(),
            Requirements {
                worker: WorkerLimits {
                    cpu_seconds: 6,
                    memory: MemoryLimit::DataBytes(64 << 20),
                },
                wall_time: Duration::from_secs(10),
                max_stdout: 4096,
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(RunError::Setup(SetupError::InvalidLimits))
    ));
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
