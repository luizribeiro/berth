use std::{
    fs::File,
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
};

use anyhow::Context;
use rustix::{
    fs::{Mode, OFlags},
    process::geteuid,
};

use crate::refused;

/// Only the account that applied the VM may have written it: root, or in user mode the user.
pub fn check_owner(path: &Path) -> anyhow::Result<()> {
    let metadata = path
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    let writable_by_others = metadata.mode() & 0o022 != 0;
    if !metadata.is_file() || metadata.uid() != geteuid().as_raw() || writable_by_others {
        return Err(refused(format!(
            "{} could have been written by somebody else",
            path.display()
        )));
    }
    Ok(())
}

/// Opens a volume or an image. The VM's account may own it, but not the directory it is in.
pub fn open(path: &Path, writable: bool) -> anyhow::Result<OwnedFd> {
    let access = if writable {
        OFlags::RDWR
    } else {
        OFlags::RDONLY
    };
    // A FIFO would block an ordinary open for ever.
    let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let context = || format!("opening {}", path.display());
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).with_context(context)?);
    if !file.metadata().with_context(context)?.is_file() {
        return Err(refused(format!("{} is not a file", path.display())));
    }
    Ok(file.into())
}
