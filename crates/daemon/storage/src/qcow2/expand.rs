//! Expansion runs in the inspection child. Only the descriptor of a standalone,
//! immutable image is available. Managed overlay chains belong to berth-archive.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::FileExt,
};

use berth_types::Sha256;
use sha2::Digest;

use super::{COMPRESSION, DIRTY, Header, LARGE_ENTRIES, MAX_HEADER, SECTOR, check};

const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
const ZERO: u64 = 1;

fn invalid(text: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text.into())
}

pub fn expand(mut image: &File, expected: Sha256, mut out: impl Write) -> io::Result<Sha256> {
    let mut start = vec![0; MAX_HEADER];
    let mut hash = sha2::Sha256::new();
    loop {
        let count = image.read(&mut start)?;
        if count == 0 {
            break;
        }
        hash.update(&start[..count]);
    }
    if Sha256::new(hash.finalize().into()) != expected {
        return Err(invalid("the image does not match its digest"));
    }
    let length = image.metadata()?.len();
    start.truncate(length.min(MAX_HEADER as u64) as usize);
    image.read_exact_at(&mut start, 0)?;
    let mut remaining = check(&start, length).map_err(invalid)?;
    let header = Header(&start);
    let features = header.u64(72).map_err(invalid)?;
    if features & (DIRTY | LARGE_ENTRIES) != 0 {
        return Err(invalid(
            "cannot expand a dirty image or extended L2 entries",
        ));
    }
    let bits = header.u32(20).map_err(invalid)?;
    let l1 = header.u64(40).map_err(invalid)?;
    let cluster = 1u64 << bits;
    let mut second = vec![0; cluster as usize];
    let mut data = vec![0; cluster as usize];
    let zstd = features & COMPRESSION != 0;
    let mut hash = sha2::Sha256::new();
    for index in 0..remaining.div_ceil(cluster * (cluster / 8)) {
        let mut entry = [0; 8];
        image.read_exact_at(&mut entry, l1 + index * 8)?;
        let table = u64::from_be_bytes(entry);
        if table == 0 {
            second.fill(0);
        } else {
            let offset = address(table, cluster)?;
            image.read_exact_at(&mut second, offset)?;
        }
        for &entry in second.as_chunks::<8>().0 {
            let entry = u64::from_be_bytes(entry);
            if entry & COMPRESSED != 0 {
                decompress(image, entry, bits, zstd, &mut data)?;
            } else if entry == 0 || entry & ZERO != 0 {
                if entry & !ZERO != 0 {
                    let offset = address(entry & !ZERO, cluster)?;
                    if offset + cluster > length {
                        return Err(invalid("a zero cluster lies outside the image"));
                    }
                }
                data.fill(0);
            } else {
                let offset = address(entry, cluster)?;
                image.read_exact_at(&mut data, offset)?;
            }
            let bytes = &data[..remaining.min(cluster) as usize];
            out.write_all(bytes)?;
            hash.update(bytes);
            remaining -= bytes.len() as u64;
            if remaining == 0 {
                return Ok(Sha256::new(hash.finalize().into()));
            }
        }
    }
    Err(invalid("the cluster tables do not cover the disk"))
}

fn address(entry: u64, cluster: u64) -> io::Result<u64> {
    let offset = entry & OFFSET;
    if entry & !(OFFSET | COPIED) != 0 || offset == 0 || !offset.is_multiple_of(cluster) {
        return Err(invalid("invalid cluster address"));
    }
    Ok(offset)
}

fn decompress(image: &File, entry: u64, bits: u32, zstd: bool, data: &mut [u8]) -> io::Result<()> {
    // The count includes the sector containing the first byte. Two clusters
    // can share a sector, so bytes after the first frame belong to neither decoder.
    let shift = 62 - (bits - 8);
    let offset = entry & ((1 << shift) - 1);
    if entry & COPIED != 0 || offset < 1 << bits {
        return Err(invalid("invalid compressed cluster"));
    }
    let sectors = ((entry & !COMPRESSED) >> shift) + 1;
    let mut packed = vec![0; (sectors * SECTOR - offset % SECTOR) as usize];
    image.read_exact_at(&mut packed, offset)?;
    let count = if zstd {
        let end = zstd::zstd_safe::find_frame_compressed_size(&packed)
            .map_err(|_| invalid("invalid zstd frame"))?;
        zstd::bulk::decompress_to_buffer(&packed[..end], data)?
    } else {
        miniz_oxide::inflate::decompress_slice_iter_to_slice(
            data,
            std::iter::once(packed.as_slice()),
            false,
            false,
        )
        .map_err(|_| invalid("invalid DEFLATE stream"))?
    };
    if count != data.len() {
        return Err(invalid("a compressed cluster has the wrong size"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Seek;

    use super::*;
    use crate::qcow2::tests::{header, put};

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

    fn decode(bytes: &[u8], expected: Sha256) -> io::Result<Vec<u8>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        file.rewind()?;
        let mut out = Vec::new();
        let digest = expand(&file, expected, &mut out)?;
        assert_eq!(digest, Sha256::of(&out));
        Ok(out)
    }

    #[test]
    fn unallocated_zero_and_partial_clusters() {
        let mut bytes = disk(3 * CLUSTER + 512);
        put(&mut bytes, L2, &(DATA as u64 | COPIED).to_be_bytes());
        put(&mut bytes, L2 + 16, &(DATA as u64 | ZERO).to_be_bytes());
        put(&mut bytes, L2 + 24, &(DATA as u64).to_be_bytes());
        bytes[DATA..].fill(77);
        let out = decode(&bytes, Sha256::of(&bytes)).unwrap();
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
        assert_eq!(decode(&bytes, Sha256::of(&bytes)).unwrap(), data);
        put(&mut bytes, 72, &COMPRESSION.to_be_bytes());
        bytes[104] = 1;
        put(&mut bytes, offset, &zstd::bulk::compress(&data, 3).unwrap());
        assert_eq!(decode(&bytes, Sha256::of(&bytes)).unwrap(), data);
        put(
            &mut bytes,
            offset,
            &zstd::bulk::compress(&data[..512], 3).unwrap(),
        );
        assert!(decode(&bytes, Sha256::of(&bytes)).is_err());
    }

    #[test]
    fn refuses_other_content_unsupported_features_and_bad_addresses() {
        let bytes = disk(CLUSTER);
        assert!(decode(&bytes, Sha256::of(&[])).is_err());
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
            assert!(
                decode(&invalid, Sha256::of(&invalid)).is_err(),
                "{at} {value:#x}"
            );
        }
    }
}
