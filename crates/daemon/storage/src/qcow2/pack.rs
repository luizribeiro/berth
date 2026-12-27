//! An immutable raw image needs no format parser. A bitmap lets us write
//! a sparse standalone v3 image sequentially, including its reference counts.

use roost_api::{Problem, ProblemCode};
use roost_types::Sha256;
use sha2::Digest;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};

use crate::{internal, staging::Staged};
use roost_image_codec::{MAGIC, MAX_VIRTUAL_SIZE, SECTOR, VERSION};

const BITS: u32 = 18;
const CLUSTER: u64 = 1 << BITS;
const ENTRIES: u64 = CLUSTER / 8;
const COUNTS: u64 = CLUSTER / 2;
const COPIED: u64 = 1 << 63;

fn damaged() -> Problem {
    Problem::new(
        ProblemCode::Unprocessable,
        "the raw image does not match its registered size and digest",
    )
}

async fn read(file: &mut File, bytes: &mut [u8]) -> Result<(), Problem> {
    file.read_exact(bytes)
        .await
        .map(|_| ())
        .map_err(|_| damaged())
}

fn has_data(bitmap: &[u64], index: u64) -> bool {
    bitmap[(index / 64) as usize] & (1 << (index % 64)) != 0
}

async fn scan(file: &mut File, size: u64, expected: Sha256) -> Result<Vec<u64>, Problem> {
    let actual = file.metadata().await.map_err(|_| damaged())?;
    if !actual.is_file()
        || actual.len() != size
        || size == 0
        || size > MAX_VIRTUAL_SIZE
        || !size.is_multiple_of(SECTOR)
    {
        return Err(damaged());
    }
    let clusters = size.div_ceil(CLUSTER);
    let mut bitmap = vec![0u64; clusters.div_ceil(64) as usize];
    let mut buffer = vec![0; CLUSTER as usize];
    let mut hash = sha2::Sha256::new();
    for index in 0..clusters {
        let bytes = &mut buffer[..CLUSTER.min(size - index * CLUSTER) as usize];
        read(file, bytes).await?;
        hash.update(&*bytes);
        if bytes.iter().any(|&byte| byte != 0) {
            bitmap[(index / 64) as usize] |= 1 << (index % 64);
        }
    }
    if Sha256::new(hash.finalize().into()) != expected {
        return Err(damaged());
    }
    file.rewind().await.map_err(|_| damaged())?;
    Ok(bitmap)
}

fn layout(tables: u64, data: u64) -> (u64, u64) {
    // The header, refcount table and L1 each fit in one cluster at 64 TiB.
    // The refcount blocks themselves must be counted as well.
    let blocks = (3 + tables + data).div_ceil(COUNTS - 1);
    let first = 3 + tables + blocks;
    (blocks, first)
}

fn entry(buffer: &mut [u8], index: u64, offset: u64) {
    let at = (index * 8) as usize;
    buffer[at..at + 8].copy_from_slice(&offset.to_be_bytes());
}

async fn metadata(staged: &mut Staged, size: u64, bitmap: &[u64]) -> Result<(), Problem> {
    let count = size.div_ceil(CLUSTER);
    let tables = count.div_ceil(ENTRIES);
    let data = bitmap
        .iter()
        .map(|word| u64::from(word.count_ones()))
        .sum::<u64>();
    let (blocks, first) = layout(tables, data);
    let total = first + data;
    staged.expect(total * CLUSTER)?;
    let l1 = 2 + blocks;
    let mut buffer = vec![0; CLUSTER as usize];
    buffer[..4].copy_from_slice(MAGIC);
    buffer[4..8].copy_from_slice(&VERSION.to_be_bytes());
    buffer[20..24].copy_from_slice(&BITS.to_be_bytes());
    buffer[24..32].copy_from_slice(&size.to_be_bytes());
    buffer[36..40].copy_from_slice(&(tables as u32).to_be_bytes());
    buffer[40..48].copy_from_slice(&(l1 * CLUSTER).to_be_bytes());
    buffer[48..56].copy_from_slice(&CLUSTER.to_be_bytes());
    buffer[56..60].copy_from_slice(&1u32.to_be_bytes());
    buffer[96..100].copy_from_slice(&4u32.to_be_bytes());
    buffer[100..104].copy_from_slice(&112u32.to_be_bytes());
    staged.write_local(&buffer).await?;
    buffer.fill(0);
    for index in 0..blocks {
        entry(&mut buffer, index, (2 + index) * CLUSTER);
    }
    staged.write_local(&buffer).await?;
    for block in 0..blocks {
        buffer.fill(0);
        let used = COUNTS.min(total - block * COUNTS);
        for field in buffer.as_chunks_mut::<2>().0.iter_mut().take(used as usize) {
            *field = 1u16.to_be_bytes();
        }
        staged.write_local(&buffer).await?;
    }
    buffer.fill(0);
    for index in 0..tables {
        entry(&mut buffer, index, COPIED | ((l1 + 1 + index) * CLUSTER));
    }
    staged.write_local(&buffer).await?;
    let mut next = first;
    for table in 0..tables {
        buffer.fill(0);
        for index in 0..ENTRIES.min(count - table * ENTRIES) {
            if has_data(bitmap, table * ENTRIES + index) {
                entry(&mut buffer, index, COPIED | (next * CLUSTER));
                next += 1;
            }
        }
        staged.write_local(&buffer).await?;
    }
    Ok(())
}

pub async fn pack(
    mut file: File,
    size: u64,
    expected: Sha256,
    staged: &mut Staged,
) -> Result<Sha256, Problem> {
    let bitmap = scan(&mut file, size, expected).await?;
    metadata(staged, size, &bitmap).await?;
    let mut buffer = vec![0; CLUSTER as usize];
    let mut hash = sha2::Sha256::new();
    for index in 0..size.div_ceil(CLUSTER) {
        let take = CLUSTER.min(size - index * CLUSTER) as usize;
        read(&mut file, &mut buffer[..take]).await?;
        hash.update(&buffer[..take]);
        if has_data(&bitmap, index) {
            buffer[take..].fill(0);
            staged.write_local(&buffer).await?;
        }
    }
    if Sha256::new(hash.finalize().into()) != expected {
        return Err(internal("the raw image changed while converting it"));
    }
    Ok(staged.digest())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_reference_count_and_the_tables_fit_even_at_the_limit() {
        let count = MAX_VIRTUAL_SIZE.div_ceil(CLUSTER);
        let tables = count.div_ceil(ENTRIES);
        assert!(tables <= ENTRIES);
        for data in [0, COUNTS - 5, COUNTS, count] {
            let (blocks, first) = layout(tables, data);
            assert!(blocks <= ENTRIES);
            assert_eq!(blocks, (first + data).div_ceil(COUNTS));
        }
    }
}
