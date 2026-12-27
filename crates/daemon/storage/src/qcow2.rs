//! QEMU opens files that a header names, so an image has to stand alone.

mod expand;
mod pack;
pub use expand::expand;
pub use pack::pack;

/// Every header that berth accepts ends before this.
pub const MAX_HEADER: usize = 64 << 10;
/// What QEMU writes at most. Berth's overlays have the same limit.
const MAX_VIRTUAL_SIZE: u64 = 64 << 40;
const SECTOR: u64 = 512;

const MAGIC: &[u8] = b"QFI\xfb";
const VERSION: u32 = 3;
/// Up to the length of the header, which every image of version 3 has.
const MIN_HEADER: u32 = 104;
const COMPRESSION_TYPE: usize = 104;

const DIRTY: u64 = 1 << 0;
const CORRUPT: u64 = 1 << 1;
const DATA_FILE: u64 = 1 << 2;
const COMPRESSION: u64 = 1 << 3;
const LARGE_ENTRIES: u64 = 1 << 4;

const END: u32 = 0;
const BACKING_FORMAT: u32 = 0xE279_2ACA;
const DATA_FILE_NAME: u32 = 0x4441_5441;
const ENCRYPTION: u32 = 0x0537_BE77;

/// QEMU's own limits for the tables that it keeps in memory.
const MAX_L1: u64 = 32 << 20;
const MAX_REFCOUNT_TABLE: u64 = 8 << 20;

struct Header<'a>(&'a [u8]);

impl Header<'_> {
    fn bytes<const N: usize>(&self, at: usize) -> Result<[u8; N], String> {
        at.checked_add(N)
            .and_then(|end| self.0.get(at..end))
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| "the header is cut short".to_owned())
    }

    fn u32(&self, at: usize) -> Result<u32, String> {
        self.bytes(at).map(u32::from_be_bytes)
    }

    fn u64(&self, at: usize) -> Result<u64, String> {
        self.bytes(at).map(u64::from_be_bytes)
    }

    fn check_extensions(&self, start: u32, cluster: u64) -> Result<(), String> {
        let mut at = start as usize;
        loop {
            let (kind, length) = (self.u32(at)?, self.u32(at + 4)?);
            match kind {
                END => return Ok(()),
                DATA_FILE_NAME => return Err("the image keeps its data in another file".into()),
                ENCRYPTION => return Err("the image is encrypted".into()),
                BACKING_FORMAT => return Err("the image needs another image".into()),
                _ => {}
            }
            // Within the header, or else the next number cannot be read.
            at = (at + 8)
                .saturating_add(length as usize)
                .next_multiple_of(8)
                .min(self.0.len());
            if at as u64 >= cluster {
                return Err("the header does not end".into());
            }
        }
    }
}

/// `start` is the beginning of the file, as far as [`MAX_HEADER`]. Returns the size of the disk.
pub fn check(start: &[u8], file: u64) -> Result<u64, String> {
    let header = Header(start);
    if !start.starts_with(MAGIC) {
        return Err("this is not a qcow2 image".into());
    }
    let version = header.u32(4)?;
    if version != VERSION {
        return Err(format!(
            "version {version} of qcow2 is not supported; convert the image with \
             `qemu-img convert -O qcow2 -o compat=1.1`"
        ));
    }
    if header.u64(8)? != 0 || header.u32(16)? != 0 {
        return Err("the image needs another image".into());
    }
    if header.u32(32)? != 0 {
        return Err("the image is encrypted".into());
    }

    let features = header.u64(72)?;
    if features & DATA_FILE != 0 {
        return Err("the image keeps its data in another file".into());
    }
    if features & CORRUPT != 0 {
        return Err("the image is marked as corrupt".into());
    }
    let unknown = features & !(DIRTY | COMPRESSION | LARGE_ENTRIES);
    if unknown != 0 {
        return Err(format!("the image has unknown features ({unknown:#x})"));
    }

    let cluster_bits = header.u32(20)?;
    if !(9..=21).contains(&cluster_bits) {
        return Err("the cluster size is not valid".into());
    }
    let cluster = 1u64 << cluster_bits;
    let length = header.u32(100)?;
    if length < MIN_HEADER || !length.is_multiple_of(8) || u64::from(length) > cluster {
        return Err("the header has no valid length".into());
    }
    let compression = if length as usize > COMPRESSION_TYPE {
        let [kind] = header.bytes(COMPRESSION_TYPE)?;
        kind
    } else {
        0
    };
    if compression > 1 || (compression != 0) != (features & COMPRESSION != 0) {
        return Err("the compression is not known".into());
    }
    header.check_extensions(length, cluster)?;

    let size = header.u64(24)?;
    if size == 0 || size > MAX_VIRTUAL_SIZE || !size.is_multiple_of(SECTOR) {
        return Err(format!("a disk cannot have {size} bytes"));
    }
    let entry = if features & LARGE_ENTRIES == 0 { 8 } else { 16 };
    let l1 = u64::from(header.u32(36)?);
    let inside = |offset: u64, length: u64| {
        offset >= cluster
            && offset.is_multiple_of(cluster)
            && offset.checked_add(length).is_some_and(|end| end <= file)
    };
    if l1 < size.div_ceil(cluster * (cluster / entry))
        || l1 * 8 > MAX_L1
        || !inside(header.u64(40)?, l1 * 8)
    {
        return Err("the table of the disk's clusters is not valid".into());
    }
    let refcounts = u64::from(header.u32(56)?) * cluster;
    if refcounts == 0
        || refcounts > MAX_REFCOUNT_TABLE
        || !inside(header.u64(48)?, refcounts)
        || header.u32(96)? > 6
    {
        return Err("the table of reference counts is not valid".into());
    }
    Ok(size)
}

/// Every file could be a raw image, so this only finds mistakes.
pub fn check_raw(start: &[u8], file: u64) -> Result<u64, String> {
    if start.starts_with(MAGIC) {
        return Err("this is a qcow2 image and not a raw one".into());
    }
    if file == 0 || file > MAX_VIRTUAL_SIZE || !file.is_multiple_of(SECTOR) {
        return Err(format!("a disk cannot have {file} bytes"));
    }
    Ok(file)
}

pub fn probe_image() -> [u8; 2048] {
    let mut image = [0; 2048];
    let fields: [(usize, &[u8]); 11] = [
        (0, MAGIC),
        (4, &VERSION.to_be_bytes()),
        (20, &9u32.to_be_bytes()),
        (24, &SECTOR.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &512u64.to_be_bytes()),
        (48, &1024u64.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &MIN_HEADER.to_be_bytes()),
        (1024, &1536u64.to_be_bytes()),
    ];
    for (at, bytes) in fields {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }
    for count in image[1536..1544].as_chunks_mut::<2>().0 {
        *count = 1u16.to_be_bytes();
    }
    image
}

#[cfg(test)]
pub mod tests {
    use proptest::prelude::*;

    use super::*;

    const FILE: u64 = 4 << 16;
    const DISK: u64 = 10 << 30;

    /// What `qemu-img create -f qcow2 x 10G` writes, as far as it matters.
    pub fn header() -> Vec<u8> {
        let mut header = vec![0; FILE as usize];
        put(&mut header, 0, MAGIC);
        put(&mut header, 4, &VERSION.to_be_bytes());
        put(&mut header, 20, &16u32.to_be_bytes());
        put(&mut header, 24, &DISK.to_be_bytes());
        put(&mut header, 36, &20u32.to_be_bytes());
        put(&mut header, 40, &(3u64 << 16).to_be_bytes());
        put(&mut header, 48, &(1u64 << 16).to_be_bytes());
        put(&mut header, 56, &1u32.to_be_bytes());
        put(&mut header, 96, &4u32.to_be_bytes());
        put(&mut header, 100, &112u32.to_be_bytes());
        header
    }

    pub fn put(header: &mut [u8], at: usize, bytes: &[u8]) {
        header[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn changed(at: usize, bytes: &[u8]) -> Result<u64, String> {
        let mut header = header();
        put(&mut header, at, bytes);
        check(&header[..MAX_HEADER], FILE)
    }

    fn extension(kind: u32, content: &[u8]) -> Result<u64, String> {
        let mut bytes = kind.to_be_bytes().to_vec();
        bytes.extend((content.len() as u32).to_be_bytes());
        bytes.extend(content);
        changed(112, &bytes)
    }

    #[test]
    fn an_image_that_stands_alone_is_accepted() {
        assert_eq!(changed(0, MAGIC), Ok(DISK));
        assert_eq!(changed(72, &DIRTY.to_be_bytes()), Ok(DISK));
        let mut large = header();
        put(&mut large, 72, &LARGE_ENTRIES.to_be_bytes());
        put(&mut large, 36, &40u32.to_be_bytes());
        assert_eq!(check(&large, FILE), Ok(DISK));
        let mut zstd = header();
        put(&mut zstd, 72, &COMPRESSION.to_be_bytes());
        put(&mut zstd, 104, &[1]);
        assert_eq!(check(&zstd, FILE), Ok(DISK));
        // The names of features, which QEMU writes into every image.
        assert_eq!(extension(0x6803_F857, &[7; 48]), Ok(DISK));
    }

    #[test]
    fn an_image_that_leads_to_another_file_is_refused() {
        for (result, reason) in [
            (changed(8, &200u64.to_be_bytes()), "needs another image"),
            (changed(16, &11u32.to_be_bytes()), "needs another image"),
            (extension(BACKING_FORMAT, b"raw"), "needs another image"),
            (changed(72, &DATA_FILE.to_be_bytes()), "in another file"),
            (extension(DATA_FILE_NAME, b"/etc/shadow"), "in another file"),
        ] {
            let error = result.unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn anything_unusual_is_refused() {
        for (at, bytes, reason) in [
            (0, &b"QFI\0"[..], "not a qcow2"),
            (4, &2u32.to_be_bytes(), "version 2"),
            (32, &2u32.to_be_bytes(), "encrypted"),
            (72, &CORRUPT.to_be_bytes(), "corrupt"),
            (72, &(1u64 << 5).to_be_bytes(), "unknown features (0x20)"),
            (72, &(1u64 << 63).to_be_bytes(), "unknown features"),
            (72, &COMPRESSION.to_be_bytes(), "compression"),
            (104, &[1], "compression"),
            (20, &8u32.to_be_bytes(), "cluster size"),
            (20, &64u32.to_be_bytes(), "cluster size"),
            (100, &72u32.to_be_bytes(), "valid length"),
            (100, &u32::MAX.to_be_bytes(), "valid length"),
            (24, &0u64.to_be_bytes(), "cannot have"),
            (24, &513u64.to_be_bytes(), "cannot have"),
            (24, &(1u64 << 62).to_be_bytes(), "cannot have"),
            (24, &(11u64 << 30).to_be_bytes(), "disk's clusters"),
            (36, &u32::MAX.to_be_bytes(), "disk's clusters"),
            (72, &LARGE_ENTRIES.to_be_bytes(), "disk's clusters"),
            (40, &FILE.to_be_bytes(), "disk's clusters"),
            (40, &(u64::MAX << 16).to_be_bytes(), "disk's clusters"),
            (48, &0u64.to_be_bytes(), "reference counts"),
            (56, &u32::MAX.to_be_bytes(), "reference counts"),
            (96, &7u32.to_be_bytes(), "reference counts"),
        ] {
            let error = changed(at, bytes).unwrap_err();
            assert!(error.contains(reason), "{at}: {error}");
        }
        let encrypted = extension(ENCRYPTION, &[0; 16]).unwrap_err();
        assert!(encrypted.contains("encrypted"), "{encrypted}");
    }

    #[test]
    fn a_header_that_is_cut_short_is_refused() {
        let header = header();
        for length in [0, 3, 4, 71, 103, 115] {
            check(&header[..length], length as u64).unwrap_err();
        }
        let endless = extension(1, &[0; 8]).and_then(|_| {
            let mut header = header.clone();
            header[112..].fill(0xff);
            check(&header, FILE)
        });
        endless.unwrap_err();
    }

    #[test]
    fn raw_images_are_whole_sectors() {
        assert_eq!(check_raw(&[0; 512], 1024), Ok(1024));
        check_raw(&header(), FILE).unwrap_err();
        for size in [0, 513, u64::MAX - 511] {
            check_raw(&[0; 512], size).unwrap_err();
        }
    }

    proptest! {
        #[test]
        fn no_header_makes_it_panic(
            changes in prop::collection::vec((0usize..200, any::<[u8; 8]>()), 0..6),
            length in 0..MAX_HEADER,
            file in any::<u64>(),
        ) {
            let mut header = header();
            for (at, bytes) in changes {
                put(&mut header, at, &bytes);
            }
            let _ = check(&header[..length], file);
            let _ = check_raw(&header[..length], file);
        }
    }
}
