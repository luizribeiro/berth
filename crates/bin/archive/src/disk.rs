use std::{
    fs::File,
    io::{self, Error},
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::fs::FileExt,
    },
    sync::Arc,
};

use rustix::{
    fs::{SeekFrom, seek},
    io::Errno,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Raw,
    Qcow2,
}

/// The descriptors of the files that a disk consists of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFiles<F> {
    Raw(F),
    /// A qcow2 file that holds what differs from `base`.
    Overlay {
        top: F,
        base: F,
        base_format: Format,
    },
}

impl DiskFiles<RawFd> {
    /// `raw`, or `qcow2:` and the format of the image below.
    pub fn parse(text: &str, first: RawFd) -> Option<Self> {
        let overlay = |base_format| Self::Overlay {
            top: first,
            base: first + 1,
            base_format,
        };
        match text {
            "raw" => Some(Self::Raw(first)),
            "qcow2:raw" => Some(overlay(Format::Raw)),
            "qcow2:qcow2" => Some(overlay(Format::Qcow2)),
            _ => None,
        }
    }

    pub fn count(&self) -> RawFd {
        match self {
            Self::Raw(_) => 1,
            Self::Overlay { .. } => 2,
        }
    }
}

/// Takes a descriptor that roost-launch left for this program.
pub fn take(number: RawFd) -> File {
    // SAFETY: the numbers come from the arguments, which name each descriptor of roost-launch once,
    // and every caller asks once for each.
    #[allow(unsafe_code)]
    File::from(unsafe { OwnedFd::from_raw_fd(number) })
}

/// The content of a disk, as a guest sees it.
pub trait Content: Send {
    fn read_at(&mut self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
    /// Where at or behind `from` something else than zeros may be.
    fn next_data(&mut self, from: u64) -> io::Result<Option<u64>>;
}

/// A disk that several threads read at once, each with a [`Content`] of its own.
pub trait Disk: Sync {
    fn size(&self) -> u64;
    fn open(&self) -> anyhow::Result<Box<dyn Content>>;
}

pub struct RawDisk {
    file: Arc<File>,
    size: u64,
}

impl RawDisk {
    pub fn new(file: File) -> io::Result<Self> {
        let size = file.metadata()?.len();
        let file = Arc::new(file);
        Ok(Self { file, size })
    }
}

impl Disk for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn open(&self) -> anyhow::Result<Box<dyn Content>> {
        Ok(Box::new(self.file.clone()))
    }
}

impl Content for Arc<File> {
    fn read_at(&mut self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_exact_at(buffer, offset)
    }

    fn next_data(&mut self, from: u64) -> io::Result<Option<u64>> {
        match seek(&**self, SeekFrom::Data(from)) {
            Ok(data) => Ok(Some(data)),
            Err(Errno::NXIO) => Ok(None),
            // The file system does not know, so everything is read.
            Err(Errno::INVAL | Errno::OPNOTSUPP) => Ok(Some(from)),
            Err(error) => Err(Error::from(error)),
        }
    }
}
