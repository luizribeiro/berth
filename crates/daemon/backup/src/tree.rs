use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, OwnedFd},
    path::Path,
};

use rustix::{
    fs::{AtFlags, CWD, FileType, Mode, OFlags},
    io::Errno,
};

#[cfg(target_os = "macos")]
mod darwin;

const FILE: Mode = Mode::from_raw_mode(0o600);
const DIRECTORY: Mode = Mode::from_raw_mode(0o700);

/// Nothing in a store is longer: that is the list of a disk with 50 TiB. Whatever is has not come from
/// roost, and would fill the memory.
const LONGEST: u64 = 1 << 30;

/// The files below a directory. Somebody else may have written to the disk before, so no link is
/// followed, wherever it is.
pub struct Tree(OwnedFd);

fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// The directory and the name of something in it.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or((".", path))
}

impl Tree {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, OFlags::empty())
    }

    fn open_with(path: &Path, extra: OFlags) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | extra;
        let root = rustix::fs::openat(CWD, path, flags, Mode::empty())?;
        #[cfg(target_os = "macos")]
        darwin::require_apfs(rustix::fs::fstatfs(&root)?.f_fstypename.map(|c| c as u8))?;
        Ok(Self(root))
    }

    /// Goes through one directory after the other, because `RestrictSUIDSGID` in the unit of roostd
    /// forbids openat2, which could refuse links by itself.
    fn at(&self, path: &str, flags: OFlags) -> io::Result<OwnedFd> {
        // A FIFO would block an ordinary open for ever.
        let flags = flags | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = if flags.contains(OFlags::CREATE) {
            FILE
        } else {
            Mode::empty()
        };
        if path.split('/').any(|name| matches!(name, "" | "..")) {
            return Err(Errno::XDEV.into());
        }
        let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut parent = None;
        for name in parents.split('/').filter(|name| !name.is_empty()) {
            parent = Some(open_in(parent.as_ref().unwrap_or(&self.0), name)?);
        }
        let parent = parent.as_ref().unwrap_or(&self.0);
        let file = rustix::fs::openat(parent, name, flags, mode)?;
        #[cfg(target_os = "macos")]
        darwin::same_volume(parent, &file)?;
        Ok(file)
    }

    fn directory(&self, path: &str) -> io::Result<OwnedFd> {
        self.at(path, OFlags::RDONLY | OFlags::DIRECTORY)
    }

    /// Whether there is such a file or directory.
    pub fn has(&self, path: &str) -> io::Result<bool> {
        let (parent, name) = split(path);
        let parent = match self.directory(parent) {
            Ok(parent) => parent,
            Err(error) if missing(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn is_file(&self, path: &str) -> io::Result<bool> {
        let (parent, name) = split(path);
        let directory = self.directory(parent)?;
        let stat = rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
    }

    pub fn make_directories(&self, path: &str) -> io::Result<()> {
        let ends = path.match_indices('/').map(|(at, _)| at);
        for end in ends.chain([path.len()]) {
            let (parent, name) = split(&path[..end]);
            let parent = self.directory(parent)?;
            match rustix::fs::mkdirat(&parent, name, DIRECTORY) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            #[cfg(target_os = "macos")]
            darwin::sync(&parent)?;
        }
        Ok(())
    }

    /// The names in a directory, or none if there is no such directory.
    pub fn names(&self, path: &str) -> io::Result<Vec<String>> {
        let directory = match self.directory(path) {
            Ok(directory) => directory,
            Err(error) if missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::new(directory)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name != "." && name != ".." {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Like [`Self::names`], for a place where somebody may have looked at the disk with a file
    /// manager: those leave files of their own everywhere, which have no names in them. A link is
    /// still an error, because what it leads to may be missed.
    pub fn names_if_directory(&self, path: &str) -> io::Result<Vec<String>> {
        match self.names(path) {
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                let (parent, name) = split(path);
                let parent = self.directory(parent)?;
                let found = rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
                match FileType::from_raw_mode(found.st_mode) {
                    FileType::RegularFile => Ok(Vec::new()),
                    _ => Err(error),
                }
            }
            names => names,
        }
    }

    pub fn read(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        self.read_up_to(path, 16 << 20, false)
    }

    fn read_up_to(&self, path: &str, limit: u64, again: bool) -> io::Result<Option<Vec<u8>>> {
        let file = match self.at(path, OFlags::RDONLY) {
            Ok(file) => File::from(file),
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("not a file"));
        }
        let limit = limit.min(LONGEST);
        if metadata.len() > limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if again {
            #[cfg(target_os = "macos")]
            rustix::fs::fcntl_nocache(&file, true)?;
            // Whoever does not know this has nothing to drop.
            #[cfg(not(target_os = "macos"))]
            let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
        }
        let mut content = Vec::new();
        (&file).take(limit + 1).read_to_end(&mut content)?;
        if content.len() as u64 > limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(Some(content))
    }

    /// Like [`Self::read`], from the disk itself if what was written has reached it.
    pub fn read_again(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let limit = if path.ends_with(".list") {
            LONGEST
        } else {
            16 << 20
        };
        self.read_again_up_to(path, limit)
    }

    pub fn read_again_up_to(&self, path: &str, limit: u64) -> io::Result<Option<Vec<u8>>> {
        self.read_up_to(path, limit, true)
    }

    /// The file has all of the content or does not exist, unless the machine goes down before
    /// [`Self::sync`].
    pub fn write(&self, path: &str, content: &[u8]) -> io::Result<()> {
        let (parent, name) = split(path);
        let directory = self.directory(parent)?;
        let temporary = format!(".{name}.part");
        // A stale temporary may be a pipe, or a hard link to another file.
        match rustix::fs::unlinkat(&directory, &*temporary, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
        let written = rustix::fs::openat(&directory, &*temporary, flags | OFlags::CLOEXEC, FILE)
            .map_err(io::Error::from)
            .and_then(|file| {
                let mut file = File::from(file);
                file.write_all(content)?;
                #[cfg(target_os = "macos")]
                darwin::sync(&file)?;
                Ok(())
            })
            .and_then(|()| {
                rustix::fs::renameat(&directory, &*temporary, &directory, name)?;
                #[cfg(target_os = "macos")]
                darwin::sync(&directory)?;
                Ok(())
            });
        if written.is_err() {
            let _ = rustix::fs::unlinkat(&directory, &*temporary, AtFlags::empty());
        }
        written
    }

    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let ((from, old), (to, new)) = (split(from), split(to));
        let (from, to) = (self.directory(from)?, self.directory(to)?);
        #[cfg(target_os = "macos")]
        darwin::sync(&open_in(&from, old)?)?;
        rustix::fs::renameat(&from, old, &to, new)?;
        #[cfg(target_os = "macos")]
        {
            darwin::sync(&to)?;
            darwin::sync(&from)
        }
        #[cfg(not(target_os = "macos"))]
        Ok(rustix::fs::fsync(&to)?)
    }

    /// Removes a file, or a directory with everything in it. It is fine if there is nothing.
    pub fn remove(&self, path: &str) -> io::Result<()> {
        let (parent, name) = split(path);
        let parent = match self.directory(parent) {
            Ok(parent) => parent,
            Err(error) if missing(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        remove_from(&parent, name)?;
        #[cfg(target_os = "macos")]
        darwin::sync(&parent)?;
        Ok(())
    }

    /// The bytes of all files below a directory.
    pub fn size(&self, path: &str) -> io::Result<u64> {
        match self.directory(path) {
            Ok(directory) => size_of(directory),
            Err(error) if missing(&error) => Ok(0),
            Err(error) => Err(error),
        }
    }

    /// Everything that was written so far is on the disk when this returns.
    pub fn sync(&self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        return darwin::sync(&self.0);
        #[cfg(not(target_os = "macos"))]
        Ok(rustix::fs::syncfs(&self.0)?)
    }

    #[cfg(target_os = "macos")]
    pub fn sync_directory(&self, path: &str) -> io::Result<()> {
        darwin::sync(&self.directory(path)?)
    }

    /// For [`std::fs::File::lock`]. Another node may use the same directory.
    pub fn lock_file(&self, path: &str) -> io::Result<File> {
        self.at(path, OFlags::RDWR | OFlags::CREATE).map(File::from)
    }
}

fn open_in(parent: impl AsFd, name: &str) -> Result<OwnedFd, Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = rustix::fs::openat(&parent, name, flags, Mode::empty())?;
    #[cfg(target_os = "macos")]
    darwin::same_volume(parent, &directory)?;
    Ok(directory)
}

fn remove_from(parent: &OwnedFd, name: &str) -> io::Result<()> {
    match rustix::fs::unlinkat(parent, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => return Ok(()),
        Err(Errno::ISDIR | Errno::PERM) => {}
        Err(error) => return Err(error.into()),
    }
    let directory = open_in(parent, name)?;
    for entry in rustix::fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        if name != "." && name != ".." {
            remove_from(&directory, &name)?;
        }
    }
    Ok(rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn size_of(directory: OwnedFd) -> io::Result<u64> {
    let mut size = 0;
    for entry in rustix::fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        if name == "." || name == ".." {
            continue;
        }
        let found = match rustix::fs::statat(&directory, &*name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(found) => found,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        size += match FileType::from_raw_mode(found.st_mode) {
            FileType::Directory => size_of(open_in(&directory, &name)?)?,
            _ => u64::try_from(found.st_size).unwrap_or_default(),
        };
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_outside_is_reached_through_a_link() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "x").unwrap();
        let inside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), inside.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), inside.path().join("file"))
            .unwrap();
        let tree = Tree::open(inside.path()).unwrap();
        for path in ["link/secret", "file", "../secret", "/etc/hostname"] {
            assert!(tree.read(path).is_err(), "{path}");
        }
        assert!(tree.write("link/new", b"y").is_err());
        assert!(tree.make_directories("link/a/b").is_err());
        assert!(tree.remove("link/secret").is_err());
        assert!(tree.names("link").is_err());
        assert!(tree.names_if_directory("link").is_err());
        tree.remove("link").unwrap();
        assert!(outside.path().join("secret").exists());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_old_temporary_never_writes_through_a_hard_link_or_pipe() {
        let directory = tempfile::tempdir().unwrap();
        let tree = Tree::open(directory.path()).unwrap();
        let temporary = directory.path().join(".ended.part");
        let original = directory.path().join("original");
        std::fs::write(&original, b"intact").unwrap();
        std::fs::hard_link(&original, &temporary).unwrap();
        tree.write("ended", b"").unwrap();
        assert_eq!(std::fs::read(original).unwrap(), b"intact");
        rustix::fs::mkfifoat(CWD, temporary, FILE).unwrap();
        tree.write("ended", b"done").unwrap();
        assert_eq!(tree.read("ended").unwrap().unwrap(), b"done");
    }

    #[test]
    fn no_file_fills_the_memory() {
        let directory = tempfile::tempdir().unwrap();
        let long = File::create(directory.path().join("long")).unwrap();
        long.set_len(LONGEST + 1).unwrap();
        let tree = Tree::open(directory.path()).unwrap();
        let error = tree.read("long").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn a_file_is_whole_or_missing() {
        let directory = tempfile::tempdir().unwrap();
        let tree = Tree::open(directory.path()).unwrap();
        assert_eq!(tree.read("a/b/c").unwrap(), None);
        assert_eq!(tree.names("a").unwrap(), [""; 0]);
        tree.make_directories("a/b").unwrap();
        tree.make_directories("a/b").unwrap();
        tree.write("a/b/c", b"one").unwrap();
        tree.write("a/b/c", b"other").unwrap();
        assert_eq!(tree.read_again("a/b/c").unwrap().unwrap(), b"other");
        assert_eq!(tree.names("a/b").unwrap(), ["c"]);
        assert_eq!(tree.names_if_directory("a/b/c").unwrap(), [""; 0]);
        assert!(tree.names("a/b/c").is_err());
        assert_eq!(tree.size("a").unwrap(), 5);
        tree.rename("a/b", "a/d").unwrap();
        assert!(tree.has("a/d/c").unwrap() && !tree.has("a/b").unwrap());
        tree.remove("a").unwrap();
        tree.remove("a").unwrap();
        assert!(!tree.has("a").unwrap());
    }
}
