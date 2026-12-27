//! The disk stream of a stopped move. Both nodes bind the same manifest and the individual
//! disk digests into the receipt. The coordinator authenticates the channel and the receipt.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Error, ErrorKind},
};

use berth_api::{Problem, ProblemCode};
use berth_backup_core::wire::{self, FromArchive, SparseDisk, ToArchive};
use berth_host::HostEffects;
use berth_privd_proto::{ArchiveJob, ArchiveKind, CoreRequest, HostReply};
use berth_types::{Blake3, GiB, Name, VmId, VolumeId};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
};

#[cfg(test)]
mod tests;

// The payload is a byte size followed by pairs of block number and data. The number
// fixes the data length, even for a partial final block. Missing blocks are all zero.
const END: u64 = u64::MAX;

/// The local volumes of one VM. IDs never cross the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volumes {
    pub vm: VmId,
    pub disks: BTreeMap<Name, (VolumeId, GiB)>,
    pub nvram: VolumeId,
    /// Only a caller-approved firmware reset omits the source EFI volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_efi_for: Option<berth_caps::BackendId>,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    Error::new(ErrorKind::InvalidData, reason.into())
}

fn problem(error: io::Error) -> Problem {
    let code = match error.kind() {
        ErrorKind::InvalidData => ProblemCode::Conflict,
        _ => ProblemCode::Unavailable,
    };
    Problem::new(
        code,
        format!("transferring the disks of a stopped VM: {error}"),
    )
}

impl Volumes {
    fn count(&self) -> u32 {
        self.disks.len() as u32 + u32::from(self.fresh_efi_for.is_none())
    }

    fn layout(&self) -> io::Result<Blake3> {
        let mut ids = BTreeSet::from([self.nvram]);
        let mut layout = match &self.fresh_efi_for {
            Some(_) if self.disks.is_empty() => {
                return Err(invalid("a fresh EFI store needs a boot disk"));
            }
            Some(target) => format!("berth/move/2/{}/fresh-efi/{target}/", self.vm),
            None => format!("berth/move/1/{}/", self.vm),
        }
        .into_bytes();
        for (name, (id, size)) in &self.disks {
            if !ids.insert(*id) {
                return Err(invalid("the same volume was named twice"));
            }
            if size.0 == 0 || size.checked_bytes().is_none() {
                return Err(invalid(format!("invalid size of disk {name}")));
            }
            layout.extend(name.as_str().as_bytes());
            layout.push(0);
            layout.extend(size.0.to_be_bytes());
        }
        Ok(Blake3::of(&layout))
    }

    fn check_size(&self, number: u32, size: u64) -> io::Result<()> {
        if let Some((name, (_, expected))) = self.disks.iter().nth(number as usize) {
            if Some(size) != expected.checked_bytes() {
                return Err(invalid(format!(
                    "disk {name} has {size} bytes, expected {expected} GiB"
                )));
            }
        } else if size == 0 {
            return Err(invalid("invalid firmware size"));
        }
        Ok(())
    }
}

struct Archive(UnixStream);

impl Archive {
    async fn open(
        host: &dyn HostEffects,
        volumes: &Volumes,
        kind: ArchiveKind,
    ) -> io::Result<Self> {
        let vm = volumes.vm;
        let ids = volumes.disks.values().map(|(id, _)| *id);
        let job = ArchiveJob {
            kind,
            volumes: ids
                .chain(volumes.fresh_efi_for.is_none().then_some(volumes.nvram))
                .collect(),
        };
        let request = CoreRequest::Archive { vm, job };
        let reply = host
            .call(request.into())
            .await
            .map_err(|error| Error::other(error.message))?;
        if reply != HostReply::Done {
            return Err(invalid("the host did not start the disk helper"));
        }
        let mut archive = Self(host.connect_archive(vm).await?);
        let command = match kind {
            ArchiveKind::Read => ToArchive::Export,
            ArchiveKind::Write => ToArchive::Import,
        };
        archive.tell(&command, &[]).await?;
        Ok(archive)
    }

    async fn tell(&mut self, message: &ToArchive, bytes: &[u8]) -> io::Result<()> {
        let header = wire::encode(message, bytes)?;
        self.0.write_all(&header).await?;
        self.0.write_all(bytes).await
    }

    async fn next(&mut self) -> io::Result<(FromArchive, Vec<u8>)> {
        let mut prefix = [0; wire::PREFIX];
        self.0.read_exact(&mut prefix).await?;
        let (head, body) = wire::lengths(prefix)?;
        let mut header = vec![0; head];
        self.0.read_exact(&mut header).await?;
        let message = wire::decode(&header)?;
        if let FromArchive::Failed(reason) = message {
            return Err(Error::other(reason));
        }
        let mut bytes = vec![0; body];
        self.0.read_exact(&mut bytes).await?;
        Ok((message, bytes))
    }
}

fn include(previous: Blake3, disk: &SparseDisk) -> Blake3 {
    let mut bytes = [0; 64];
    bytes[..32].copy_from_slice(previous.as_bytes());
    bytes[32..].copy_from_slice(disk.digest().as_bytes());
    Blake3::of(&bytes)
}

/// The source remains blocked until the coordinator has settled ownership.
pub async fn send(
    host: &dyn HostEffects,
    volumes: &Volumes,
    output: &mut (impl AsyncWrite + Unpin + ?Sized),
) -> Result<Blake3, Problem> {
    export(host, volumes, output).await.map_err(problem)
}

async fn export(
    host: &dyn HostEffects,
    volumes: &Volumes,
    output: &mut (impl AsyncWrite + Unpin + ?Sized),
) -> io::Result<Blake3> {
    let mut digest = volumes.layout()?;
    let mut archive = Archive::open(host, volumes, ArchiveKind::Read).await?;
    output.write_all(digest.as_bytes()).await?;
    let mut next = archive.next().await?;
    for number in 0..volumes.count() {
        let (FromArchive::Disk { disk, size }, body) = next else {
            return Err(invalid("missing disk"));
        };
        if number != disk || !body.is_empty() {
            return Err(invalid("unexpected disk"));
        }
        volumes.check_size(number, size)?;
        output.write_u64(size).await?;
        let mut seen = SparseDisk::new(size);
        loop {
            next = archive.next().await?;
            let (FromArchive::Piece { disk, part, digest }, bytes) = &next else {
                break;
            };
            if *disk != number || seen.add(*part, bytes)? != *digest {
                return Err(invalid("incorrect disk block"));
            }
            output.write_u64(*part).await?;
            output.write_all(bytes).await?;
        }
        output.write_u64(END).await?;
        digest = include(digest, &seen);
    }
    if next != (FromArchive::End, Vec::new()) {
        return Err(invalid("unexpected data after the last disk"));
    }
    output.write_all(digest.as_bytes()).await?;
    output.flush().await?;
    Ok(digest)
}

/// The destination must reserve fresh raw volumes exclusively for this operation.
/// A retry replaces partial content. A successful return includes sync and readback.
pub async fn receive(
    host: &dyn HostEffects,
    volumes: &Volumes,
    input: &mut (impl AsyncRead + Unpin + ?Sized),
) -> Result<Blake3, Problem> {
    import(host, volumes, input).await.map_err(problem)
}

async fn import(
    host: &dyn HostEffects,
    volumes: &Volumes,
    input: &mut (impl AsyncRead + Unpin + ?Sized),
) -> io::Result<Blake3> {
    let mut digest = volumes.layout()?;
    let mut expected = [0; 32];
    input.read_exact(&mut expected).await?;
    if digest != Blake3::new(expected) {
        return Err(invalid("the disk layout belongs to another definition"));
    }
    let mut archive = Archive::open(host, volumes, ArchiveKind::Write).await?;
    let mut buffer = vec![0; wire::BLOCK as usize];
    for disk in 0..volumes.count() {
        let size = input.read_u64().await?;
        volumes.check_size(disk, size)?;
        archive.tell(&ToArchive::BeginDisk { size }, &[]).await?;
        let mut seen = SparseDisk::new(size);
        loop {
            let part = input.read_u64().await?;
            if part == END {
                break;
            }
            let bytes = &mut buffer[..seen.length(part)?];
            input.read_exact(bytes).await?;
            seen.add(part, bytes)?;
            archive
                .tell(&ToArchive::Piece { disk, part }, bytes)
                .await?;
            crate::failpoint!("move.after_piece");
        }
        let verify = ToArchive::VerifyDisk {
            digest: seen.digest(),
        };
        archive.tell(&verify, &[]).await?;
        digest = include(digest, &seen);
    }
    input.read_exact(&mut expected).await?;
    if digest != Blake3::new(expected) {
        return Err(invalid("the disk transfer digest differs from the source"));
    }
    archive.tell(&ToArchive::End, &[]).await?;
    if archive.next().await? != (FromArchive::End, Vec::new()) {
        return Err(invalid("the stored disks were not verified"));
    }
    Ok(digest)
}
