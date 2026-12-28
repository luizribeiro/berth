//! Real daemons in temporary directories. Tests that need guests are ignored by default;
//! `just e2e <file>` builds what they need and runs them.

mod client_env;
mod console;
mod env;
mod fleet;
mod guests;
mod instance;
mod lab;
mod snapshot;

pub use client_env::{ClientEnv, run};
pub use console::Console;
pub use env::{bin, bundle, fixture};
pub use fleet::Member;
pub use guests::BOOT_ID;
pub use instance::{Instance, InstanceOptions, Target};
pub use lab::{Lab, VmHandle};
pub use snapshot::Snapshot;

pub async fn check_guest_copy(
    vm: &str,
    run: impl AsyncFn(&[&str]) -> anyhow::Result<std::process::Output>,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("source");
    let copy = dir.path().join("copy");
    let file = "/tmp/roost-roundtrip.bin";
    let remote = format!("{vm}:{file}");
    // Cross stream frame boundaries with binary data and a short final write.
    let mut bytes: Vec<_> = (0..32_768u32).flat_map(u32::to_le_bytes).collect();
    bytes.push(0xff);
    std::fs::write(&source, &bytes)?;
    let checked = async |args: &[&str]| -> anyhow::Result<Vec<u8>> {
        let output = run(args).await?;
        anyhow::ensure!(
            output.status.success(),
            "{args:?} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    };
    let source = source.to_str().expect("UTF-8 test path");
    checked(&["vm", "cp", source, &remote]).await?;
    let read = checked(&["vm", "exec", vm, "--no-stdin", "--", "cat", file]).await?;
    anyhow::ensure!(read == bytes, "guest read different uploaded bytes");
    checked(&["vm", "cp", &remote, copy.to_str().expect("UTF-8 test path")]).await?;
    anyhow::ensure!(std::fs::read(copy)? == bytes, "downloaded bytes differ");
    Ok(())
}

pub fn assert_vm_identity(original: &roost_api::Vm, current: &roost_api::Vm) {
    assert_eq!(current.metadata.id, original.metadata.id);
    assert_eq!(current.metadata.project_id, original.metadata.project_id);
    assert_eq!(current.metadata.owner, original.metadata.owner);
    assert_eq!(current.status.disks, original.status.disks);
    assert_eq!(current.status.nics.len(), original.status.nics.len());
    for (here, there) in current.status.nics.iter().zip(&original.status.nics) {
        assert_eq!((&here.name, here.mac), (&there.name, there.mac));
    }
}

/// The CLI asks for the final eight characters to confirm receipt of the sheet.
pub fn confirmation(sheet: &str) -> &str {
    let mut keys = sheet
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("AGE-SECRET-KEY-PQ-1"));
    let key = keys.next().expect("missing recovery key");
    assert!(keys.next().is_none() && key.is_ascii() && !key.contains(char::is_whitespace));
    &key[key.len() - 8..]
}
