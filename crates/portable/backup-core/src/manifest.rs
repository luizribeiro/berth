use std::collections::BTreeMap;

use roost_auth::{PublicKey, SignError, Signer};
use roost_types::{
    BackupId, FleetId, HowTaken, Name, NodeId, ObjectId, SeriesId, Sha256, UnixMillis, VmId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    BackupDir, DOMAIN, EfiStore, ListError, PieceList, SeriesDir, list_file, signature_from_der,
    signature_to_der,
};

/// What anybody who has the store may know about a backup, signed by the node that made it.
///
/// The file has these bytes and no others, without spaces: `restore.sh` looks for the names and
/// digests in [`Self::files`] as text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub backup: BackupId,
    pub taken_at: UnixMillis,
    pub how: HowTaken,
    pub fleet: FleetId,
    pub node: NodeId,
    /// The key of the node, whose id is the digest of it.
    pub signer: PublicKey,
    pub vm: VmId,
    /// Not its name, which is nobody's business.
    pub project: ObjectId,
    pub series: SeriesInfo,
    /// By the name of the disk, or [`EfiStore::disk`].
    pub disks: BTreeMap<String, DiskInfo>,
    pub left_out: Vec<LeftOut>,
    /// The digest of every other file of the backup.
    pub files: BTreeMap<String, Sha256>,
    /// The version of roost that made it.
    pub roost: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesInfo {
    pub id: SeriesId,
    /// Whom the pieces are encrypted to.
    pub recipient: String,
    /// The digest of [`crate::BACKUP_KEY`].
    pub digest: Sha256,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    /// In bytes, as the guest sees it.
    pub size: u64,
    /// The image that it was made from. Its content is in the backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Sha256>,
}

/// Something of the VM that is not in the backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeftOut {
    pub what: String,
    pub why: String,
}

/// Written by whoever keeps the backup, when it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Received {
    /// Counts the backups of the VM. The clock can be wrong.
    pub number: u64,
    pub at: UnixMillis,
    /// Nobody can delete it earlier over the API.
    pub stays_until: UnixMillis,
    /// How many bytes came with it, besides what earlier backups had brought already.
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("the manifest cannot be read: {0}")]
    Malformed(String),
    #[error("the manifest is not the one that its node signed")]
    BadSignature,
    #[error("the manifest is that of another backup")]
    WrongPlace,
    #[error("{0} is not in the manifest")]
    Unlisted(String),
    #[error("{0} is not the file that was signed")]
    Changed(String),
    #[error("{file}: {error}")]
    List { file: String, error: ListError },
}

impl Manifest {
    /// The bytes of the file and of its signature.
    pub fn sign(&self, signer: &dyn Signer) -> Result<(Vec<u8>, Vec<u8>), SignError> {
        let bytes = serde_json::to_vec(self).map_err(|error| SignError(error.to_string()))?;
        let signature = signer.sign(DOMAIN, &bytes)?;
        let signature = signature_to_der(&signature)
            .ok_or_else(|| SignError("the signature has no other form".to_owned()))?;
        Ok((bytes, signature))
    }

    /// Reads a manifest that the node in it has signed. Whether that node is one to trust is for the
    /// caller to know.
    pub fn open(bytes: &[u8], signature: &[u8]) -> Result<Self, ManifestError> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| ManifestError::Malformed(error.to_string()))?;
        let key = &manifest.signer;
        let signature = signature_from_der(signature).ok_or(ManifestError::BadSignature)?;
        let is_its_key = NodeId::from_digest(&key.digest()) == manifest.node;
        if !is_its_key || !key.verify(DOMAIN, bytes, &signature) {
            return Err(ManifestError::BadSignature);
        }
        let mut has_efi = false;
        for name in manifest.disks.keys() {
            if EfiStore::from_disk(name).is_some() {
                if has_efi {
                    return Err(ManifestError::Malformed(
                        "multiple EFI variable stores".into(),
                    ));
                }
                has_efi = true;
            } else if name.parse::<Name>().is_err() {
                return Err(ManifestError::Malformed("invalid disk name".into()));
            }
        }
        Ok(manifest)
    }

    pub fn series_dir(&self) -> SeriesDir {
        SeriesDir {
            fleet: self.fleet,
            node: self.node,
            vm: self.vm,
            series: self.series.id,
        }
    }

    /// Fails for a backup that somebody has put in the place of another one.
    pub fn check_place(&self, series: &SeriesDir, backup: &BackupDir) -> Result<(), ManifestError> {
        if (self.series_dir(), self.backup) != (*series, backup.backup) {
            return Err(ManifestError::WrongPlace);
        }
        Ok(())
    }

    pub fn check_file(&self, name: &str, content: &[u8]) -> Result<(), ManifestError> {
        let signed = self.files.get(name);
        let signed = signed.ok_or_else(|| ManifestError::Unlisted(name.to_owned()))?;
        if Sha256::of(content) != *signed {
            return Err(ManifestError::Changed(name.to_owned()));
        }
        Ok(())
    }

    /// The pieces of a disk from the content of its list.
    pub fn list(&self, disk: &str, content: &[u8]) -> Result<PieceList, ManifestError> {
        let file = list_file(disk);
        self.check_file(&file, content)?;
        let text = std::str::from_utf8(content)
            .map_err(|error| ManifestError::Malformed(error.to_string()))?;
        let list = PieceList::parse(text);
        let list = list.map_err(|error| ManifestError::List { file, error })?;
        let size = self.disks.get(disk).map(|disk| disk.size);
        if size != Some(list.size) {
            return Err(ManifestError::Unlisted(disk.to_owned()));
        }
        Ok(list)
    }
}
