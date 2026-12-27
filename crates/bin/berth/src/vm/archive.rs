//! What travels between this machine and a guest when files are copied: a tar archive, because the
//! system of almost every guest can make one and read one.

use std::{
    cell::Cell,
    collections::HashSet,
    ffi::OsStr,
    fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use tar::{Archive, Builder, EntryType, Header};
use tempfile::NamedTempFile;
use tokio::sync::mpsc;

/// For the header of a file, its name included. A guest that sends a name without an end would
/// otherwise fill the memory of this machine.
const MAX_HEADER: u64 = 1 << 20;
/// Tar fills the last part that it writes with zeros.
const MAX_REST: u64 = 1 << 20;
/// Without the bits by which a program gets the rights of its owner.
const MODE: u32 = 0o777;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Copied {
    pub files: u64,
    pub bytes: u64,
    /// Links and devices, which are not files.
    pub left_out: u64,
}

/// Packs each source under its name.
pub fn pack(output: impl Write, sources: &[(PathBuf, String)]) -> anyhow::Result<Copied> {
    let mut packer = Packer {
        archive: Builder::new(output),
        copied: Copied::default(),
    };
    for (path, name) in sources {
        // Whoever names a link means what is behind it.
        let metadata = fs::metadata(path).with_context(|| path.display().to_string())?;
        packer.add(path, Path::new(name), &metadata)?;
    }
    packer.archive.into_inner()?.flush()?;
    Ok(packer.copied)
}

struct Packer<W: Write> {
    archive: Builder<W>,
    copied: Copied,
}

impl<W: Write> Packer<W> {
    fn add(&mut self, path: &Path, name: &Path, metadata: &Metadata) -> anyhow::Result<()> {
        let kind = metadata.file_type();
        if kind.is_dir() {
            let mut header = header(EntryType::Directory, metadata);
            self.archive.append_data(&mut header, name, io::empty())?;
            let entries = fs::read_dir(path).and_then(|entries| {
                let names = entries.map(|entry| Ok(entry?.file_name()));
                names.collect::<io::Result<Vec<_>>>()
            });
            for entry in entries.with_context(|| path.display().to_string())? {
                let path = path.join(&entry);
                let metadata = path.symlink_metadata();
                let metadata = metadata.with_context(|| path.display().to_string())?;
                self.add(&path, &name.join(&entry), &metadata)?;
            }
        } else if kind.is_file() {
            let file = File::open(path).with_context(|| path.display().to_string())?;
            let mut header = header(EntryType::Regular, metadata);
            header.set_size(metadata.len());
            let content = Exactly {
                reader: file,
                left: metadata.len(),
            };
            let added = self.archive.append_data(&mut header, name, content);
            added.with_context(|| path.display().to_string())?;
            self.copied.files += 1;
            self.copied.bytes += metadata.len();
        } else if kind.is_symlink() {
            let target = fs::read_link(path).with_context(|| path.display().to_string())?;
            let mut header = header(EntryType::Symlink, metadata);
            let added = self.archive.append_link(&mut header, name, target);
            added.with_context(|| path.display().to_string())?;
        } else {
            self.copied.left_out += 1;
        }
        Ok(())
    }
}

fn header(kind: EntryType, metadata: &Metadata) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(metadata.mode() & MODE);
    header.set_mtime(metadata.mtime().try_into().unwrap_or_default());
    header.set_uid(0);
    header.set_gid(0);
    header.set_size(0);
    header
}

/// The size of a file comes before its content, and somebody may write to the file meanwhile.
struct Exactly {
    reader: File,
    left: u64,
}

impl Read for Exactly {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = usize::try_from(self.left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.reader.read(&mut buffer[..most])?;
        if read == 0 && most > 0 {
            return Err(io::Error::other("the file got shorter while it was read"));
        }
        self.left -= read as u64;
        Ok(read)
    }
}

/// Puts what the guest sent as `name` at `target`. The guest may send anything, so only files and
/// directories arrive, and nothing outside of `target`. A link of its choice would lead a later
/// copy, or whoever opens it, to another file of this machine.
pub fn unpack(input: impl Read, name: &OsStr, target: &Path) -> anyhow::Result<Copied> {
    let budget = Rc::new(Cell::new(Some(MAX_HEADER)));
    let mut archive = Archive::new(Metered {
        reader: input,
        budget: Rc::clone(&budget),
    });
    let place = |sent: &Path| place(sent, name, target);
    let mut copied = Copied::default();
    let mut written = HashSet::new();
    let mut entries = archive.entries()?;
    loop {
        budget.set(Some(MAX_HEADER));
        let Some(entry) = entries.next() else {
            break;
        };
        budget.set(None);
        let mut entry = entry?;
        let path = place(&entry.path()?)?;
        let mode = entry.header().mode()? & MODE;
        match entry.header().entry_type() {
            EntryType::Directory => {
                if !path.is_dir() {
                    // It has to be possible to put something in.
                    let made = DirBuilder::new().mode(mode | 0o700).create(&path);
                    made.with_context(|| path.display().to_string())?;
                }
            }
            EntryType::Regular | EntryType::Continuous => {
                let size = entry.size();
                write(&path, mode, size, &mut entry)?;
                written.insert(path);
                copied.files += 1;
                copied.bytes += size;
            }
            // Another name of a file that came before.
            EntryType::Link => {
                let first = entry.link_name()?.context("a link to nothing")?;
                let first = place(&first)?;
                if !written.contains(&first) {
                    bail!("the guest sent a link to {}", first.display());
                }
                let mut file = File::open(&first)?;
                let size = file.metadata()?.len();
                write(&path, mode, size, &mut file)?;
                written.insert(path);
                copied.files += 1;
                copied.bytes += size;
            }
            // Its header alone could stand for any number of zeros.
            EntryType::GNUSparse => bail!("the guest sent {} in pieces", path.display()),
            _ => copied.left_out += 1,
        }
        // Its rest does not count for the next header.
        io::copy(&mut entry, &mut io::sink())?;
    }
    // Whoever stops listening before the guest has said everything cannot tell whether it worked.
    budget.set(None);
    let mut rest = archive.into_inner().take(MAX_REST);
    if io::copy(&mut rest, &mut io::sink())? == MAX_REST {
        bail!("the guest did not stop after the end of the archive");
    }
    Ok(copied)
}

/// Where something goes that the guest sent.
fn place(sent: &Path, name: &OsStr, target: &Path) -> anyhow::Result<PathBuf> {
    let unasked = || format!("the guest sent {}, which nobody asked for", sent.display());
    let parts = sent.components();
    let mut parts = parts.filter(|part| *part != Component::CurDir);
    if parts.next() != Some(Component::Normal(name)) {
        bail!(unasked());
    }
    let mut path = target.to_owned();
    for part in parts {
        let Component::Normal(part) = part else {
            bail!(unasked());
        };
        path.push(part);
        check_child(&path)?;
    }
    Ok(path)
}

/// A device or link is a valid destination only when the user names it explicitly.
pub(super) fn check_child(path: &Path) -> anyhow::Result<()> {
    let kind = match path.symlink_metadata() {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| path.display().to_string()),
    };
    if kind.is_symlink() {
        bail!(
            "{} is a link, and nothing from a guest is written through it",
            path.display()
        );
    }
    if !kind.is_file() && !kind.is_dir() {
        bail!("{} is no ordinary file or directory", path.display());
    }
    Ok(())
}

fn write(path: &Path, mode: u32, size: u64, content: &mut impl Read) -> anyhow::Result<()> {
    put(path, mode, size, content).with_context(|| path.display().to_string())
}

/// Leaves behind either all of a file or what was there before.
fn put(path: &Path, mode: u32, size: u64, content: &mut impl Read) -> io::Result<()> {
    let Ok(there) = fs::metadata(path) else {
        beside(path, mode, size, content)?.persist(path)?;
        return Ok(());
    };
    if there.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !there.is_file() {
        // Such as /dev/stdout.
        return fill(
            &mut OpenOptions::new().write(true).open(path)?,
            size,
            content,
        );
    }
    // Whoever kept others from reading the file still means that. The path can be a link, which stays.
    let (path, mode) = (path.canonicalize()?, there.mode() & MODE);
    let file = beside(&path, mode, size, content)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    file.persist(path)?;
    Ok(())
}

/// A file that is not yet in the place of the one at `path`.
fn beside(path: &Path, mode: u32, size: u64, content: &mut impl Read) -> io::Result<NamedTempFile> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let mut file = tempfile::Builder::new()
        .prefix(".berth-")
        .permissions(Permissions::from_mode(mode))
        .tempfile_in(parent.unwrap_or(Path::new(".")))?;
    fill(file.as_file_mut(), size, content)?;
    Ok(file)
}

fn fill(file: &mut File, size: u64, content: &mut impl Read) -> io::Result<()> {
    if io::copy(&mut content.take(size), file)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Reads no more than the budget while there is one.
struct Metered<R> {
    reader: R,
    budget: Rc<Cell<Option<u64>>>,
}

impl<R: Read> Read for Metered<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buffer)?;
        if let Some(budget) = self.budget.get() {
            let left = budget.checked_sub(read as u64);
            let endless = || io::Error::other("the guest sent a name without an end");
            self.budget.set(Some(left.ok_or_else(endless)?));
        }
        Ok(read)
    }
}

/// What one thread writes and a task sends.
pub struct Outlet(pub mpsc::Sender<Bytes>);

impl Write for Outlet {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let sent = self.0.blocking_send(Bytes::copy_from_slice(data));
        sent.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What a task receives and one thread reads.
pub struct Inlet {
    pub source: mpsc::Receiver<Bytes>,
    pub held: Bytes,
}

impl Read for Inlet {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.held.is_empty() {
            match self.source.blocking_recv() {
                Some(data) => self.held = data,
                None => return Ok(0),
            }
        }
        let count = self.held.len().min(buffer.len());
        buffer[..count].copy_from_slice(&self.held.split_to(count));
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// What a guest may send: any header with any name.
    fn archive(entries: &[(EntryType, &str, &str)]) -> Vec<u8> {
        let mut archive = Builder::new(Vec::new());
        for (kind, name, content) in entries {
            let mut header = Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(0o4755);
            let is_link = matches!(kind, EntryType::Link | EntryType::Symlink);
            let content = if is_link {
                header.set_link_name_literal(content).unwrap();
                ""
            } else {
                content
            };
            header.set_size(content.len() as u64);
            let field = &mut header.as_old_mut().name;
            field[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            archive.append(&header, content.as_bytes()).unwrap();
        }
        archive.into_inner().unwrap()
    }

    fn take(archive: &[u8], target: &Path) -> Result<Copied, String> {
        unpack(archive, OsStr::new("site"), target).map_err(|error| format!("{error:#}"))
    }

    #[test]
    fn a_directory_arrives_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let long = "n".repeat(200);
        fs::create_dir_all(from.join("empty")).unwrap();
        fs::write(from.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(from.join("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(from.join(&long), vec![7; 100_000]).unwrap();
        symlink("run.sh", from.join("link")).unwrap();
        let mut packed = Vec::new();
        let sent = pack(&mut packed, &[(from.clone(), "site".into())]).unwrap();
        assert_eq!((sent.files, sent.bytes), (2, 100_010));

        let got = take(&packed, &to).unwrap();
        let expected = Copied {
            left_out: 1,
            ..sent
        };
        assert_eq!(got, expected);
        assert_eq!(fs::read(to.join(&long)).unwrap(), vec![7; 100_000]);
        assert!(to.join("empty").is_dir());
        assert!(!to.join("link").exists());
        let mode = to.join("run.sh").metadata().unwrap().mode();
        assert_eq!(mode & 0o700, 0o700);
        // It may be there already, and be there for reading only.
        for (mode, file) in [(0o400, "run.sh"), (0o600, &*long)] {
            fs::set_permissions(to.join(file), fs::Permissions::from_mode(mode)).unwrap();
            fs::write(from.join(file), "again").unwrap();
        }
        let mut packed = Vec::new();
        pack(&mut packed, &[(from, "site".into())]).unwrap();
        take(&packed, &to).unwrap();
        for (mode, file) in [(0o400, "run.sh"), (0o600, &*long)] {
            assert_eq!(fs::read(to.join(file)).unwrap(), b"again");
            assert_eq!(to.join(file).metadata().unwrap().mode() & 0o777, mode);
        }
        assert_eq!(fs::read_dir(&to).unwrap().count(), 3);
    }

    #[test]
    fn a_guest_writes_only_what_was_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let outside = dir.path().join("outside");
        fs::create_dir(&target).unwrap();
        fs::write(&outside, "mine").unwrap();
        for name in ["site/../../outside", "/outside", "other", "..", "/site"] {
            let refused = take(&archive(&[(EntryType::Regular, name, "x")]), &target);
            assert!(refused.unwrap_err().contains("nobody asked for"), "{name}");
        }
        // The guest cannot make a link, and one that is there leads nowhere.
        let through = [
            (EntryType::Symlink, "site/link", "../outside"),
            (EntryType::Regular, "site/link", "x"),
        ];
        assert_eq!(take(&archive(&through), &target).unwrap().left_out, 1);
        assert_eq!(fs::read(target.join("link")).unwrap(), b"x");
        fs::remove_file(target.join("link")).unwrap();
        symlink(&outside, target.join("link")).unwrap();
        symlink(dir.path(), target.join("up")).unwrap();
        for name in ["site/link", "site/up/outside"] {
            let refused = take(&archive(&[(EntryType::Regular, name, "x")]), &target);
            assert!(refused.unwrap_err().contains("is a link"), "{name}");
        }
        let hard = archive(&[(EntryType::Link, "site/copy", "site/other")]);
        assert!(take(&hard, &target).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"mine");
    }

    #[test]
    fn a_file_with_two_names_is_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let sent = archive(&[
            (EntryType::Directory, "site/", ""),
            (EntryType::Regular, "site/one", "content"),
            (EntryType::Link, "site/two", "site/one"),
        ]);
        let target = dir.path().join("site");
        assert_eq!(take(&sent, &target).unwrap().files, 2);
        assert_eq!(fs::read(target.join("two")).unwrap(), b"content");
        let mode = target.join("one").metadata().unwrap().mode();
        assert_eq!(mode & 0o7000, 0);
    }

    #[test]
    fn half_a_file_is_not_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let sent = archive(&[(EntryType::Regular, "site", "content")]);
        let target = dir.path().join("site");
        assert!(take(&sent[..515], &target).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        fs::write(&target, "mine").unwrap();
        assert!(take(&sent[..515], &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"mine");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Whoever names a link or a device of this machine means it.
    #[test]
    fn a_file_goes_through_what_somebody_here_named() {
        let dir = tempfile::tempdir().unwrap();
        let sent = archive(&[(EntryType::Regular, "site", "content")]);
        let (link, file) = (dir.path().join("link"), dir.path().join("file"));
        fs::write(&file, "mine").unwrap();
        symlink("file", &link).unwrap();
        take(&sent, &link).unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read(&file).unwrap(), b"content");
        take(&sent, Path::new("/dev/null")).unwrap();
        let refused = take(&sent, dir.path()).unwrap_err();
        assert!(refused.contains("is a directory"), "{refused}");
    }

    #[test]
    fn what_comes_after_the_end_of_an_archive_is_heard_and_has_an_end() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("site");
        let sent = archive(&[(EntryType::Regular, "site", "content")]);
        let mut padding = io::repeat(0).take(9 << 10);
        let got = unpack(
            sent.as_slice().chain(&mut padding),
            OsStr::new("site"),
            &target,
        );
        assert_eq!(got.unwrap().files, 1);
        assert_eq!(padding.limit(), 0);
        let endless = sent.as_slice().chain(io::repeat(0));
        let refused = unpack(endless, OsStr::new("site"), &target).unwrap_err();
        assert!(refused.to_string().contains("did not stop"), "{refused}");
    }

    /// Neither the memory nor the disk of this machine is for the guest to fill with nothing.
    #[test]
    fn a_name_has_an_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::GNULongName);
        header.set_size(1 << 40);
        header.set_cksum();
        let name = header.as_bytes().as_slice();
        let refused = unpack(name.chain(io::repeat(b'n')), OsStr::new("site"), dir.path());
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains("without an end"), "{refused}");
        let zeros = archive(&[(EntryType::GNUSparse, "site", "")]);
        assert!(take(&zeros, &dir.path().join("site")).is_err());
    }
}
