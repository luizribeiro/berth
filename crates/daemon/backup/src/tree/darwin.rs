use std::{
    fs::{self, Metadata},
    io,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use berth_hostfx::{Paths, daemon_uid};
use berth_types::Name;

use rustix::{
    fs::{OFlags, fcntl_fullfsync, fstat},
    io::{Errno, retry_on_intr},
};

use super::Tree;

impl Tree {
    pub fn on_mac(path: &Path, paths: &Paths) -> io::Result<Self> {
        let Some((parent, name)) = path.parent().zip(path.file_name()) else {
            return Err(io::Error::other("choose a private directory for backups"));
        };
        // A trailing slash would let open follow a link despite O_NOFOLLOW.
        let path = parent.join(name);
        let tree = Self::open_with(&path, OFlags::NOFOLLOW)?;
        let held = fstat(&tree.0)?;
        let uid = daemon_uid(paths).map_err(io::Error::other)?;
        if held.st_uid != uid || held.st_mode & 0o077 != 0 {
            return Err(io::Error::other(
                "the Mac backup directory must be private (0700) and owned by this user",
            ));
        }
        let real = path.canonicalize()?;
        let check = |other: &Path| -> io::Result<()> {
            let other = other.canonicalize()?;
            if contains(&real, &other)? || contains(&other, &real)? {
                return Err(io::Error::other(format!(
                    "the backup directory overlaps the node's state, runtime or storage pool at {}",
                    other.display()
                )));
            }
            Ok(())
        };
        check(paths.state())?;
        check(paths.runtime())?;
        match fs::read_dir(paths.pools()) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.parse::<Name>().is_ok())
                    {
                        check(&entry.path())?;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        for found in [real.metadata()?, path.symlink_metadata()?] {
            if !found.is_dir() || found.dev() != held.st_dev as u64 || found.ino() != held.st_ino {
                return Err(io::Error::other(
                    "the Mac backup directory changed while opening it",
                ));
            }
        }
        Ok(tree)
    }
}

fn contains(parent: &Path, child: &Path) -> io::Result<bool> {
    // APFS may accept multiple spellings of the same directory.
    let id = |m: Metadata| (m.dev(), m.ino());
    let parent = id(parent.metadata()?);
    for ancestor in child.ancestors() {
        if id(ancestor.metadata()?) == parent {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn require_apfs(kind: [u8; 16]) -> io::Result<()> {
    if !kind.starts_with(b"apfs\0") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "macOS backups require an APFS directory supporting F_FULLFSYNC",
        ));
    }
    Ok(())
}

pub(super) fn same_volume(parent: impl AsFd, child: impl AsFd) -> Result<(), Errno> {
    if fstat(parent)?.st_dev != fstat(child)?.st_dev {
        return Err(Errno::XDEV);
    }
    Ok(())
}

pub(super) fn sync(file: impl AsFd) -> io::Result<()> {
    // File::sync_all can silently fall back to fsync without a drive cache flush.
    Ok(retry_on_intr(|| fcntl_fullfsync(&file))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;

    #[test]
    fn only_apfs_with_a_working_full_sync_is_accepted() {
        let mut kind = [0; 16];
        kind[..4].copy_from_slice(b"apfs");
        require_apfs(kind).unwrap();
        kind[4] = b'x';
        assert_eq!(
            require_apfs(kind).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(sync(socket).is_err());
    }

    #[test]
    fn a_retried_backup_can_publish_only_complete_files() {
        let root = tempfile::tempdir().unwrap();
        let tree = Tree::open(root.path()).unwrap();
        tree.make_directories("series/.new").unwrap();
        tree.write("series/.new/list", b"first").unwrap();
        std::fs::write(root.path().join("series/.new/.list.part"), b"partial").unwrap();
        drop(tree);
        let tree = Tree::open(root.path()).unwrap();
        tree.make_directories("series/.new").unwrap();
        assert_eq!(
            tree.read_again("series/.new/list").unwrap().unwrap(),
            b"first"
        );
        tree.write("series/.new/list", b"complete").unwrap();
        tree.sync().unwrap();
        tree.rename("series/.new", "series/done").unwrap();
        drop(tree);
        let tree = Tree::open(root.path()).unwrap();
        tree.sync_directory("series").unwrap();
        assert_eq!(tree.names("series").unwrap(), ["done"]);
        assert_eq!(tree.names("series/done").unwrap(), ["list"]);
        assert_eq!(
            tree.read_again("series/done/list").unwrap().unwrap(),
            b"complete"
        );
    }
}
