use std::os::unix::fs::FileExt;

use berth_types::{GiB, ImageFormat, Sha256};

use crate::{HostError, error::Context};

const CLUSTER_BITS: u32 = 16;
const CLUSTER: u64 = 1 << CLUSTER_BITS;
const ENTRY: u64 = 8;
const HEADER_LEN: u32 = 112;
const BACKING_FORMAT: u32 = 0xE279_2ACA;
/// Header, refcount table and first refcount block.
const FIXED_CLUSTERS: u64 = 3;
/// QEMU's own limit for the L1 table is 32 MiB, far above this.
const MAX_SIZE: GiB = GiB(64 << 10);

const VERSION: u32 = 3;
const NO_ENCRYPTION: u32 = 0;
const NO_SNAPSHOTS: [u8; 12] = [0; 12];
/// Incompatible, compatible and autoclear features.
const NO_FEATURES: [u8; 24] = [0; 24];
/// Two bytes for each count.
const REFCOUNT_ORDER: u32 = 4;
const NO_COMPRESSION: [u8; 8] = [0; 8];
const END_OF_EXTENSIONS: [u8; 8] = [0; 8];

fn virtual_bytes(size: GiB) -> Result<u64, HostError> {
    size.checked_bytes()
        .filter(|&bytes| bytes > 0 && size <= MAX_SIZE)
        .ok_or_else(|| HostError::Invalid(format!("a volume cannot have {size} GiB")))
}

fn l1_entries(virtual_bytes: u64) -> u64 {
    virtual_bytes.div_ceil(CLUSTER * (CLUSTER / ENTRY))
}

fn clusters(l1_entries: u64) -> u64 {
    FIXED_CLUSTERS + (l1_entries * ENTRY).div_ceil(CLUSTER)
}

/// The bytes of an empty overlay. One that a VMM wrote to only has more.
pub(crate) fn overlay_length(size: GiB) -> Result<u64, HostError> {
    virtual_bytes(size).map(|bytes| clusters(l1_entries(bytes)) * CLUSTER)
}

/// Writes an empty overlay into an empty file.
///
/// `qemu-img` could do it, but then root would run a large C program for the sake of 200 bytes. The
/// backing file name is the digest of the image: berth opens the image itself, and the launcher
/// compares the name with the launch file.
pub(crate) fn write_overlay(
    file: &std::fs::File,
    base: &Sha256,
    base_format: ImageFormat,
    size: GiB,
) -> Result<(), HostError> {
    let bytes = virtual_bytes(size)?;
    let l1_entries = l1_entries(bytes);
    let clusters = clusters(l1_entries);

    let header = header(base, base_format, bytes, l1_entries);
    let refcount_table = (2 * CLUSTER).to_be_bytes();
    let refcounts: Vec<u8> = (0..clusters).flat_map(|_| 1u16.to_be_bytes()).collect();
    file.write_all_at(&header, 0)
        .and_then(|()| file.write_all_at(&refcount_table, CLUSTER))
        .and_then(|()| file.write_all_at(&refcounts, 2 * CLUSTER))
        .and_then(|()| file.set_len(clusters * CLUSTER))
        .context("writing", "a new overlay")
}

fn header(base: &Sha256, base_format: ImageFormat, bytes: u64, l1_entries: u64) -> Vec<u8> {
    let format: &[u8] = match base_format {
        ImageFormat::Qcow2 => b"qcow2",
        ImageFormat::Raw => b"raw",
    };
    let mut extensions = Vec::new();
    extensions.extend(BACKING_FORMAT.to_be_bytes());
    extensions.extend((format.len() as u32).to_be_bytes());
    extensions.extend(format);
    extensions.resize(extensions.len().next_multiple_of(8), 0);
    extensions.extend(END_OF_EXTENSIONS);

    let name = base.to_string();
    let name_at = u64::from(HEADER_LEN) + extensions.len() as u64;
    let refcount_table_at = CLUSTER;
    let refcount_table_clusters = 1u32;
    let l1_at = FIXED_CLUSTERS * CLUSTER;

    let mut header = b"QFI\xfb".to_vec();
    header.extend(VERSION.to_be_bytes());
    header.extend(name_at.to_be_bytes());
    header.extend((name.len() as u32).to_be_bytes());
    header.extend(CLUSTER_BITS.to_be_bytes());
    header.extend(bytes.to_be_bytes());
    header.extend(NO_ENCRYPTION.to_be_bytes());
    header.extend((l1_entries as u32).to_be_bytes());
    header.extend(l1_at.to_be_bytes());
    header.extend(refcount_table_at.to_be_bytes());
    header.extend(refcount_table_clusters.to_be_bytes());
    header.extend(NO_SNAPSHOTS);
    header.extend(NO_FEATURES);
    header.extend(REFCOUNT_ORDER.to_be_bytes());
    header.extend(HEADER_LEN.to_be_bytes());
    header.extend(NO_COMPRESSION);
    header.extend(extensions);
    header.extend(name.as_bytes());
    header
}

#[cfg(test)]
mod tests {
    use berth_types::Blake3;

    use super::*;

    fn overlay(size: GiB) -> Result<Vec<u8>, HostError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        write_overlay(
            file.as_file(),
            &Sha256::of(b"image"),
            ImageFormat::Qcow2,
            size,
        )?;
        Ok(std::fs::read(file.path()).unwrap())
    }

    fn number(bytes: &[u8], at: usize) -> u64 {
        u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn the_header_names_the_base_by_digest() {
        let bytes = overlay(GiB(10)).unwrap();
        assert_eq!(&bytes[..8], b"QFI\xfb\0\0\0\x03");
        let at = usize::try_from(number(&bytes, 8)).unwrap();
        assert_eq!(
            &bytes[at..at + 64],
            Sha256::of(b"image").to_string().as_bytes()
        );
        assert_eq!(number(&bytes, 24), 10 << 30);
        assert_eq!(number(&bytes, 72), 0, "incompatible features");
        assert_eq!(bytes.len() as u64, 4 * CLUSTER);
    }

    /// `qemu-img check` of QEMU 11.1 accepted a file with these bytes.
    #[test]
    fn the_layout_does_not_change_by_accident() {
        let digest = |size| Blake3::of(&overlay(GiB(size)).unwrap()).to_string();
        insta::assert_snapshot!(format!("{}\n{}", digest(10), digest(5000)));
    }

    #[test]
    fn impossible_sizes_are_refused() {
        for size in [0, (64 << 10) + 1, u64::MAX] {
            overlay(GiB(size)).unwrap_err();
        }
    }
}
