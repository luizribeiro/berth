//! A stopped move carries the bytes visible to the guest, including its firmware variables.

use std::{
    fs::File,
    os::unix::{fs::FileExt, net::UnixStream},
};

use anyhow::{Context, bail, ensure};
use roost_backup_core::wire::{self, BLOCK, FromArchive, SparseDisk, ToArchive};
use roost_types::Blake3;

use crate::{
    Site,
    disk::{Disk, DiskFiles, RawDisk, take},
    next,
    read::is_zero,
};

fn scan(
    disk: &dyn Disk,
    mut visit: impl FnMut(u64, &[u8], Blake3) -> anyhow::Result<()>,
) -> anyhow::Result<Blake3> {
    let mut content = disk.open()?;
    let mut seen = SparseDisk::new(disk.size());
    let mut bytes = vec![0; usize::try_from(BLOCK)?];
    let mut from = 0;
    while from < disk.size() {
        let Some(data) = content.next_data(from)? else {
            break;
        };
        ensure!(data >= from, "the disk went backwards");
        let part = data / BLOCK;
        let length = seen.length(part)?;
        let block = &mut bytes[..length];
        content.read_at(block, part * BLOCK)?;
        if !is_zero(block) {
            let digest = seen.add(part, block)?;
            visit(part, block, digest)?;
        }
        from = (part * BLOCK).saturating_add(BLOCK);
    }
    Ok(seen.digest())
}

pub fn export(source: &dyn Disk, disk: u32, mut stream: &UnixStream) -> anyhow::Result<()> {
    let size = source.size();
    wire::send(&mut stream, &FromArchive::Disk { disk, size }, &[])?;
    scan(source, |part, bytes, digest| {
        let message = FromArchive::Piece { disk, part, digest };
        wire::send(&mut stream, &message, bytes)?;
        Ok(())
    })?;
    Ok(())
}

// Holes must not retain data from a failed attempt or the firmware template. Keep the
// original length throughout, so even an interrupted reset leaves a usable staging volume.
fn clear(file: &File, _size: u64) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::{
            fs::{FallocateFlags, fallocate},
            io::Errno,
        };
        let flags = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
        match fallocate(file, flags, 0, _size) {
            Ok(()) => return Ok(()),
            Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let zero = vec![0; usize::try_from(BLOCK)?];
    scan(&RawDisk::new(file.try_clone()?)?, |part, bytes, _| {
        file.write_all_at(&zero[..bytes.len()], part * BLOCK)?;
        Ok(())
    })?;
    Ok(())
}

fn fill(file: File, disk: u32, stream: &UnixStream) -> anyhow::Result<()> {
    let (ToArchive::BeginDisk { size }, _) = next(stream)? else {
        bail!("missing disk size");
    };
    let length = file.metadata()?.len();
    ensure!(
        size > 0 && size == length,
        "the disk has {length} bytes, expected {size}"
    );
    clear(&file, size)?;
    let mut seen = SparseDisk::new(size);
    let expected = loop {
        match next(stream)? {
            (ToArchive::Piece { disk: number, part }, bytes) if number == disk => {
                seen.add(part, &bytes)?;
                file.write_all_at(&bytes, part * BLOCK)?;
            }
            (ToArchive::VerifyDisk { digest }, _) => break digest,
            _ => bail!("unexpected disk block"),
        }
    };
    ensure!(
        seen.digest() == expected,
        "the received disk differs from the source"
    );
    file.sync_all().context("syncing the disk")?;
    let stored = scan(&RawDisk::new(file)?, |_, _, _| Ok(()))?;
    ensure!(
        stored == expected,
        "the stored disk differs from the source"
    );
    Ok(())
}

pub fn import(site: &Site, stream: &UnixStream) -> anyhow::Result<()> {
    for (number, disk) in site.disks.iter().enumerate() {
        let DiskFiles::Raw(fd) = disk else {
            bail!("a move needs a raw target volume");
        };
        fill(take(*fd), u32::try_from(number)?, stream)
            .with_context(|| format!("receiving disk {number}"))?;
    }
    ensure!(next(stream)?.0 == ToArchive::End, "too many disks");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receive(file: &File, data: &[u8], expected: Blake3) -> anyhow::Result<()> {
        let (mut sender, stream) = UnixStream::pair()?;
        let size = u64::try_from(data.len())?;
        wire::send(&mut sender, &ToArchive::BeginDisk { size }, &[])?;
        wire::send(&mut sender, &ToArchive::Piece { disk: 0, part: 0 }, data)?;
        wire::send(
            &mut sender,
            &ToArchive::VerifyDisk { digest: expected },
            &[],
        )?;
        fill(file.try_clone()?, 0, &stream)
    }

    #[test]
    fn retry_clears_earlier_data_without_changing_length() {
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(b"partial", BLOCK * 2).unwrap();
        clear(&file, BLOCK * 2 + 7).unwrap();
        assert_eq!(file.metadata().unwrap().len(), BLOCK * 2 + 7);
        let mut bytes = [1; 7];
        file.read_exact_at(&mut bytes, BLOCK * 2).unwrap();
        assert_eq!(bytes, [0; 7]);
    }

    #[test]
    fn the_target_must_have_the_same_size_and_digest() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(4).unwrap();
        let mut disk = SparseDisk::new(4);
        disk.add(0, b"vars").unwrap();
        let digest = disk.digest();
        assert!(receive(&file, b"var", digest).is_err());
        assert_eq!(file.metadata().unwrap().len(), 4);
        assert!(receive(&file, b"data", digest).is_err());
        receive(&file, b"vars", digest).unwrap();
        let mut stored = [0; 4];
        file.read_exact_at(&mut stored, 0).unwrap();
        assert_eq!(&stored, b"vars");
    }

    #[test]
    fn an_explicit_zero_block_cannot_pass_the_sparse_readback() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(4).unwrap();
        let mut disk = SparseDisk::new(4);
        disk.add(0, &[0; 4]).unwrap();
        let error = receive(&file, &[0; 4], disk.digest()).unwrap_err();
        assert!(error.to_string().contains("stored disk"), "{error}");
    }
}
