use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::AsFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::Path,
};

use rustix::{
    fs::{AtFlags, CWD, Mode, OFlags},
    io::Errno,
};

use crate::{HostError, error::Context};

/// Small files that roost wrote itself.
const MAX_RECORD: u64 = 1 << 20;

/// Creates the directory if needed and gives it exactly these permissions, whatever the umask.
pub(crate) fn make_dir(path: &Path, mode: u32) -> Result<(), HostError> {
    let (directory, _) = create_dir_in(CWD, path, path, mode)?;
    directory
        .set_permissions(Permissions::from_mode(mode))
        .context("setting the permissions of", path.display())
}

/// Opens `name` in `parent`, and says whether it had to be created. The umask applies to `mode`, and
/// what is there already stays as it is. `path` is for messages.
pub(crate) fn create_dir_in(
    parent: impl AsFd,
    name: &Path,
    path: &Path,
    mode: u32,
) -> Result<(File, bool), HostError> {
    let created = match rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(mode as _)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error).context("creating", path.display()),
    };
    Ok((open_dir_in(parent, name, path)?, created))
}

pub(crate) fn open_dir(path: &Path) -> Result<File, HostError> {
    open_dir_in(CWD, path, path)
}

/// Refuses a symbolic link in the last component.
fn open_dir_in(parent: impl AsFd, name: &Path, path: &Path) -> Result<File, HostError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::openat(parent, name, flags, Mode::empty())
        .map(File::from)
        .context("opening", path.display())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Access {
    Read,
    Write,
}

/// Opens `name` without ever leaving `directory` or following a link, because someone less
/// privileged may be able to write there.
pub(crate) fn open_beneath(
    directory: &Path,
    name: &str,
    access: Access,
) -> Result<File, HostError> {
    let access = match access {
        Access::Read => OFlags::RDONLY,
        Access::Write => OFlags::WRONLY,
    };
    #[cfg(target_os = "macos")]
    let opened = {
        if Path::new(name).file_name() != Some(name.as_ref()) {
            return Err(HostError::Invalid(format!("{name} is not a file name")));
        }
        rustix::fs::openat(
            open_dir(directory)?,
            name,
            access | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .context("opening", directory.join(name).display())?
    };
    #[cfg(not(target_os = "macos"))]
    let opened = {
        use rustix::fs::ResolveFlags;
        let parent = rustix::fs::open(
            directory,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("opening", directory.display())?;
        rustix::fs::openat2(
            &parent,
            name,
            // A FIFO would block an ordinary open for ever.
            access | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
        .context("opening", directory.join(name).display())?
    };
    Ok(File::from(opened))
}

/// Whether there is anything of this name, also a link that leads nowhere.
pub(crate) fn exists_in(parent: impl AsFd, name: &str, path: &Path) -> Result<bool, HostError> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error).context("looking for", path.join(name).display()),
    }
}

pub(crate) fn sync_dir(path: &Path) -> Result<(), HostError> {
    let directory = open_dir(path)?;
    rustix::fs::fsync(directory.as_fd()).context("syncing", path.display())
}

/// After this returns, a crash leaves either the old content or the new one.
pub(crate) fn write_atomic(path: &Path, content: &[u8], mode: u32) -> Result<(), HostError> {
    let parent = parent(path)?;
    let temporary = temporary(path)?;
    let mut file = create_new(&temporary, mode)?;
    file.write_all(content)
        .and_then(|()| file.sync_all())
        .context("writing", temporary.display())?;
    fs::rename(&temporary, path).context("replacing", path.display())?;
    sync_dir(parent)
}

pub(crate) fn write_if_changed(path: &Path, content: &[u8], mode: u32) -> Result<bool, HostError> {
    if fs::read(path).is_ok_and(|current| current == content) {
        return Ok(false);
    }
    write_atomic(path, content, mode)?;
    Ok(true)
}

/// Points `link` at `target`, which may be relative to the link, in one step.
pub(crate) fn link_atomic(target: &Path, link: &Path) -> Result<(), HostError> {
    let temporary = temporary(link)?;
    remove_file(&temporary)?;
    std::os::unix::fs::symlink(target, &temporary).context("creating", temporary.display())?;
    fs::rename(&temporary, link).context("replacing", link.display())?;
    sync_dir(parent(link)?)
}

/// An empty file to be renamed into place. Replaces what an earlier crash left behind.
pub(crate) fn create_new(path: &Path, mode: u32) -> Result<File, HostError> {
    remove_file(path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .context("creating", path.display())?;
    file.set_permissions(Permissions::from_mode(mode))
        .context("setting the permissions of", path.display())?;
    Ok(file)
}

fn parent(path: &Path) -> Result<&Path, HostError> {
    path.parent()
        .ok_or_else(|| HostError::Invalid(format!("{} has no parent", path.display())))
}

pub(crate) fn temporary(path: &Path) -> Result<std::path::PathBuf, HostError> {
    let name = path
        .file_name()
        .ok_or_else(|| HostError::Invalid(format!("{} has no name", path.display())))?;
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(".new");
    Ok(path.with_file_name(temporary))
}

/// Whether [`temporary`] makes such names.
pub(crate) fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".new")
}

/// `None` when the file does not exist.
pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>, HostError> {
    let file = match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file.context("opening", path.display())?,
    };
    let mut content = Vec::new();
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut content)
        .context("reading", path.display())?;
    if content.len() as u64 > MAX_RECORD {
        return Err(HostError::Invalid(format!(
            "{} is too large",
            path.display()
        )));
    }
    Ok(Some(content))
}

pub(crate) fn read_text(path: &Path) -> Result<Option<String>, HostError> {
    read(path)?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|_| HostError::Invalid(format!("{} is not text", path.display())))
        })
        .transpose()
}

/// Whether there was a file.
pub(crate) fn remove_file(path: &Path) -> Result<bool, HostError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("removing", path.display()),
    }
}

/// Never follows a link in the tree, so the tree may belong to someone less privileged.
pub(crate) fn remove_tree(path: &Path) -> Result<(), HostError> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).context("removing", path.display())
        }
        _ => Ok(()),
    }
}

/// The names in a directory that parse as `T`. Empty when the directory does not exist.
pub(crate) fn entries<T: std::str::FromStr>(path: &Path) -> Result<Vec<T>, HostError> {
    let listing = match fs::read_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        listing => listing.context("listing", path.display())?,
    };
    let mut names = Vec::new();
    for entry in listing {
        let entry = entry.context("listing", path.display())?;
        names.extend(
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok()),
        );
    }
    Ok(names)
}

#[test]
fn an_open_stays_inside_its_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("files");
    fs::create_dir(&dir).unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, b"").unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
    for name in ["link", "../outside", outside.to_str().unwrap()] {
        open_beneath(&dir, name, Access::Read).unwrap_err();
    }
}
