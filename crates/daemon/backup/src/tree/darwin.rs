use std::{io, os::fd::AsFd};

use rustix::{
    fs::{fcntl_fullfsync, fstat},
    io::{Errno, retry_on_intr},
};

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
