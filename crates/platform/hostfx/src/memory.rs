//! The most memory that all VMs together may use. It holds without roostd, also once the host has
//! booted again.

use std::path::PathBuf;

use roost_types::MiB;

use crate::{HostError, Paths, files, render::vms_slice};

fn drop_in(paths: &Paths) -> PathBuf {
    let directory = paths.units().join(format!("{}.d", vms_slice(paths)));
    directory.join("roost.conf")
}

pub(crate) fn set_limit(
    paths: &Paths,
    limit: Option<MiB>,
    reload: impl FnOnce() -> Result<(), HostError>,
) -> Result<(), HostError> {
    let kept = paths.memory_limit();
    if let Some(limit) = limit {
        let text = format!("# Written by roost.\n[Slice]\nMemoryMax={limit}M\n");
        files::write_if_changed(&kept, text.as_bytes(), 0o644)?;
        install(paths)?;
        return reload();
    }
    // As long as it is there, systemd may still have the limit, and whoever asks again gets here.
    if files::remove_file(&drop_in(paths))? || kept.exists() {
        reload()?;
    }
    files::remove_file(&kept)?;
    Ok(())
}

/// Gives systemd what [`set_limit`] kept. Its own directory is empty after a reboot.
pub(crate) fn install(paths: &Paths) -> Result<bool, HostError> {
    let path = drop_in(paths);
    match files::read_text(&paths.memory_limit())? {
        Some(text) => {
            let directory = path.with_file_name("");
            std::fs::create_dir_all(&directory).map_err(|source| HostError::Io {
                context: format!("creating {}", directory.display()),
                source,
            })?;
            files::write_atomic(&path, text.as_bytes(), 0o644)?;
            Ok(true)
        }
        None => files::remove_file(&path),
    }
}
