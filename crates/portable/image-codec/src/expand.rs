use std::io::Write;

use super::{
    COMPRESSION, CodecError, DIRTY, Header, LARGE_ENTRIES, MAX_HEADER, ReadAt, SECTOR, check,
};

const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
const ZERO: u64 = 1;

pub fn expand_qcow2(
    image: &impl ReadAt,
    expected_raw_len: Option<u64>,
    out: &mut impl Write,
) -> Result<(), CodecError> {
    let length = image.len();
    let mut start = vec![0; length.min(MAX_HEADER as u64) as usize];
    if !start.is_empty() {
        image.read_exact_at(0, &mut start)?;
    }
    let mut remaining = check(&start, length)?;
    if expected_raw_len.is_some_and(|expected| remaining != expected) {
        return Err(CodecError::WrongExpectedSize);
    }
    let header = Header(&start);
    let features = header.u64(72)?;
    if features & (DIRTY | LARGE_ENTRIES) != 0 {
        return Err(CodecError::unsupported(
            "cannot expand a dirty image or extended L2 entries",
        ));
    }
    if features & COMPRESSION != 0 {
        return Err(CodecError::unsupported(
            "Zstandard qcow2 expansion is unavailable",
        ));
    }
    let bits = header.u32(20)?;
    let l1 = header.u64(40)?;
    // The header check restricts clusters to at most 2 MiB.
    let cluster = 1usize << bits;
    let cluster_bytes = cluster as u64;
    let mut second = vec![0; cluster];
    let mut data = vec![0; cluster];
    for index in 0..remaining.div_ceil(cluster_bytes * (cluster_bytes / 8)) {
        let mut entry = [0; 8];
        read_cluster(image, length, l1 + index * 8, &mut entry)?;
        let table = u64::from_be_bytes(entry);
        if table == 0 {
            second.fill(0);
        } else {
            let offset = address(table, cluster_bytes)?;
            read_cluster(image, length, offset, &mut second)?;
        }
        for &entry in second.as_chunks::<8>().0 {
            let entry = u64::from_be_bytes(entry);
            if entry & COMPRESSED != 0 {
                decompress(image, length, entry, bits, &mut data)?;
            } else if entry == 0 || entry & ZERO != 0 {
                if entry & !ZERO != 0 {
                    let offset = address(entry & !ZERO, cluster_bytes)?;
                    if !inside(length, offset, cluster_bytes) {
                        return Err(CodecError::invalid("a zero cluster lies outside the image"));
                    }
                }
                data.fill(0);
            } else {
                let offset = address(entry, cluster_bytes)?;
                read_cluster(image, length, offset, &mut data)?;
            }
            let bytes = &data[..remaining.min(cluster_bytes) as usize];
            out.write_all(bytes)?;
            remaining -= bytes.len() as u64;
            if remaining == 0 {
                return Ok(());
            }
        }
    }
    Err(CodecError::invalid(
        "the cluster tables do not cover the disk",
    ))
}

fn inside(length: u64, offset: u64, size: u64) -> bool {
    offset.checked_add(size).is_some_and(|end| end <= length)
}

fn read_cluster(
    image: &impl ReadAt,
    length: u64,
    offset: u64,
    bytes: &mut [u8],
) -> Result<(), CodecError> {
    if !inside(length, offset, bytes.len() as u64) {
        return Err(CodecError::Truncated);
    }
    image.read_exact_at(offset, bytes)?;
    Ok(())
}

fn address(entry: u64, cluster: u64) -> Result<u64, CodecError> {
    let offset = entry & OFFSET;
    if entry & !(OFFSET | COPIED) != 0 || offset == 0 || !offset.is_multiple_of(cluster) {
        return Err(CodecError::invalid("invalid cluster address"));
    }
    Ok(offset)
}

fn decompress(
    image: &impl ReadAt,
    length: u64,
    entry: u64,
    bits: u32,
    data: &mut [u8],
) -> Result<(), CodecError> {
    // The count includes the sector containing the first byte. Two clusters
    // can share a sector, so the decoder stops at the end of the DEFLATE stream.
    let shift = 62 - (bits - 8);
    let offset = entry & ((1 << shift) - 1);
    if entry & COPIED != 0 || offset < 1 << bits {
        return Err(CodecError::invalid("invalid compressed cluster"));
    }
    let sectors = ((entry & !COMPRESSED) >> shift) + 1;
    // After rejecting COPIED, at most 13 sector bits remain for a 2 MiB cluster.
    let packed_len = sectors * SECTOR - offset % SECTOR;
    if !inside(length, offset, packed_len) {
        return Err(CodecError::Truncated);
    }
    let mut packed = vec![0; packed_len as usize];
    image.read_exact_at(offset, &mut packed)?;
    let count = miniz_oxide::inflate::decompress_slice_iter_to_slice(
        data,
        std::iter::once(packed.as_slice()),
        false,
        false,
    )
    .map_err(|_| CodecError::invalid("invalid DEFLATE stream"))?;
    if count != data.len() {
        return Err(CodecError::invalid(
            "a compressed cluster has the wrong size",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use super::*;
    use crate::tests::{header, put};

    const CLUSTER: usize = 1 << 16;
    const L1: usize = 3 * CLUSTER;
    const L2: usize = 4 * CLUSTER;
    const DATA: usize = 5 * CLUSTER;

    fn disk(size: usize) -> Vec<u8> {
        let mut disk = header();
        put(&mut disk, 24, &(size as u64).to_be_bytes());
        put(&mut disk, L1, &(COPIED | L2 as u64).to_be_bytes());
        disk.resize(DATA + CLUSTER, 0);
        disk
    }

    fn decode(bytes: &[u8]) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::new();
        expand_qcow2(&TestBytes(bytes), None, &mut out)?;
        Ok(out)
    }

    struct TestBytes<'a>(&'a [u8]);

    impl ReadAt for TestBytes<'_> {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }

        fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
            let offset = usize::try_from(offset).map_err(io::Error::other)?;
            let mut bytes = self.0.get(offset..).ok_or(io::ErrorKind::UnexpectedEof)?;
            bytes.read_exact(dst)
        }
    }

    #[test]
    fn reads_maximum_clusters_above_four_gib() {
        const BITS: u32 = 21;
        const BIG: usize = 1 << BITS;
        const L1: u64 = (1 << 32) + BIG as u64;
        const L2: u64 = L1 + BIG as u64;
        const ALLOCATED: u64 = L2 + BIG as u64;
        const PACKED: u64 = ALLOCATED + BIG as u64 + 17;
        const PACKED_BYTES: u64 = (4 << 20) - 17;
        const SIZE: u64 = (2 * BIG) as u64 + 512;

        struct Sparse {
            header: Vec<u8>,
            compressed: Vec<u8>,
        }

        impl ReadAt for Sparse {
            fn len(&self) -> u64 {
                PACKED + PACKED_BYTES
            }

            fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
                match offset {
                    0 => bytes.copy_from_slice(&self.header[..bytes.len()]),
                    L1 => bytes.copy_from_slice(&(COPIED | L2).to_be_bytes()),
                    L2 => {
                        assert_eq!(bytes.len(), BIG);
                        put(bytes, 0, &(COPIED | ALLOCATED).to_be_bytes());
                        let entry = COMPRESSED | ((8192 - 1) << (62 - (BITS - 8))) | PACKED;
                        put(bytes, 8, &entry.to_be_bytes());
                    }
                    ALLOCATED => {
                        assert_eq!(bytes.len(), BIG);
                        bytes.fill(31);
                    }
                    PACKED => {
                        assert_eq!(bytes.len() as u64, PACKED_BYTES);
                        bytes[..self.compressed.len()].copy_from_slice(&self.compressed);
                    }
                    _ => panic!("unexpected read at {offset:#x}"),
                }
                Ok(())
            }
        }

        let mut header = header();
        put(&mut header, 20, &BITS.to_be_bytes());
        put(&mut header, 24, &SIZE.to_be_bytes());
        put(&mut header, 36, &1u32.to_be_bytes());
        put(&mut header, 40, &L1.to_be_bytes());
        put(&mut header, 48, &(BIG as u64).to_be_bytes());
        let image = Sparse {
            header,
            compressed: miniz_oxide::deflate::compress_to_vec(&vec![29; BIG], 1),
        };
        let mut out = Vec::new();
        assert!(matches!(
            expand_qcow2(&image, Some(SIZE - 512), &mut out),
            Err(CodecError::WrongExpectedSize)
        ));
        assert!(out.is_empty());
        expand_qcow2(&image, Some(SIZE), &mut out).unwrap();
        assert_eq!(out.len() as u64, SIZE);
        assert!(out[..BIG].iter().all(|&b| b == 31));
        assert!(out[BIG..2 * BIG].iter().all(|&b| b == 29));
        assert_eq!(out[2 * BIG..], [0; 512]);
    }

    #[test]
    fn unallocated_zero_and_partial_clusters() {
        let mut bytes = disk(3 * CLUSTER + 512);
        put(&mut bytes, L2, &(DATA as u64 | COPIED).to_be_bytes());
        put(&mut bytes, L2 + 16, &(DATA as u64 | ZERO).to_be_bytes());
        put(&mut bytes, L2 + 24, &(DATA as u64).to_be_bytes());
        bytes[DATA..].fill(77);
        let out = decode(&bytes).unwrap();
        assert_eq!(out.len(), 3 * CLUSTER + 512);
        assert_eq!(out[..CLUSTER], [77; CLUSTER]);
        assert_eq!(out[CLUSTER..3 * CLUSTER], [0; 2 * CLUSTER]);
        assert_eq!(out[3 * CLUSTER..], [77; 512]);
    }

    #[test]
    fn compressed_clusters_may_share_a_sector_but_must_fill_a_whole_cluster() {
        let mut bytes = disk(CLUSTER);
        let data = vec![23; CLUSTER];
        let offset = DATA + 480;
        let entry = COMPRESSED | (1 << 54) | offset as u64;
        put(&mut bytes, L2, &entry.to_be_bytes());
        put(
            &mut bytes,
            offset,
            &miniz_oxide::deflate::compress_to_vec(&data, 6),
        );
        assert_eq!(decode(&bytes).unwrap(), data);
        put(
            &mut bytes,
            offset,
            &miniz_oxide::deflate::compress_to_vec(&data[..512], 6),
        );
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn zstandard_can_still_be_admitted_but_not_expanded() {
        let mut bytes = disk(CLUSTER);
        put(&mut bytes, 72, &COMPRESSION.to_be_bytes());
        bytes[104] = 1;
        assert_eq!(check(&bytes, bytes.len() as u64).unwrap(), CLUSTER as u64);
        let error = decode(&bytes).unwrap_err();
        assert!(error.to_string().contains("Zstandard"));
    }

    #[test]
    fn refuses_other_content_unsupported_features_and_bad_addresses() {
        let bytes = disk(CLUSTER);
        for (at, value) in [
            (8, 512),
            (72, DIRTY),
            (72, LARGE_ENTRIES),
            (L1, 512),
            (L1, 0x1000_0000),
            (L1, u64::MAX),
            (L2, 0x1000_0000),
            (L2, DATA as u64 | 2),
            (L2, COPIED | COMPRESSED | DATA as u64),
            (L2, COMPRESSED | DATA as u64),
        ] {
            let mut invalid = bytes.clone();
            put(&mut invalid, at, &value.to_be_bytes());
            assert!(decode(&invalid).is_err(), "{at} {value:#x}");
        }
    }
}
