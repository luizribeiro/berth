#![cfg(unix)]

use std::{
    env,
    fs::File,
    io::{self, Write},
    os::unix::fs::FileExt,
};

use roost_image_codec::{ReadAt, expand_qcow2, inspect};
use roost_types::{ImageFormat, Sha256};
use sha2::Digest;

const SOURCE_BYTES: u64 = 339_214_336;
const SOURCE: &str = "8027754de5a5838fbc511e142a4f9727e9477e77e61c531e52e29d6276c34ea9";
const RAW_BYTES: u64 = 3_221_225_472;
const RAW: &str = "9a712e9b7dd21f8346583fa1fbf45ddfaecd9d97524b3b1c26db3e9bd876d138";

struct Source(File);

impl ReadAt for Source {
    fn len(&self) -> u64 {
        SOURCE_BYTES
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(dst, offset)
    }
}

#[derive(Default)]
struct Hash(sha2::Sha256, u64);

impl Write for Hash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        self.1 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Hash {
    fn check(self, bytes: u64, digest: &str) {
        assert_eq!(self.1, bytes);
        assert_eq!(Sha256::new(self.0.finalize().into()).to_string(), digest);
    }
}

#[test]
#[ignore = "requires a local pinned Debian 13 ARM64 cloud image in ROOST_CODEC_DEBIAN_QCOW2; shows image.inspect image.expand on any"]
fn pinned_debian_cloud_image() -> io::Result<()> {
    let path = env::var_os("ROOST_CODEC_DEBIAN_QCOW2")
        .ok_or_else(|| io::Error::other("set ROOST_CODEC_DEBIAN_QCOW2 to the pinned image"))?;
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    assert!(metadata.is_file());
    assert_eq!(metadata.len(), SOURCE_BYTES);
    let mut source = Hash::default();
    io::copy(&mut file, &mut source)?;
    source.check(SOURCE_BYTES, SOURCE);

    let file = Source(file);
    assert_eq!(
        inspect(&file, ImageFormat::Qcow2).map_err(io::Error::other)?,
        RAW_BYTES
    );
    let mut raw = Hash::default();
    expand_qcow2(&file, Some(RAW_BYTES), &mut raw).map_err(io::Error::other)?;
    raw.check(RAW_BYTES, RAW);
    Ok(())
}
