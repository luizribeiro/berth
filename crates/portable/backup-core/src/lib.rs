//! What lies in a backup store, and nothing that reads or writes files.
//!
//! Every later version of roost reads what this one wrote, and so does `restore.sh` without roost.
//! Readers pass over fields that they do not know. Whatever a reader of today would misunderstand
//! needs another [`FORMAT`].

mod definition;
mod door;
mod label;
mod layout;
mod list;
mod manifest;
mod seal;
pub mod wire;

pub use definition::{BackedUpVm, DefinitionError, SavedIdentity};
pub use door::BackupDoor;
pub use label::KeyLabel;
pub use layout::{
    BACKUP_KEY, BackupDir, DEFINITION, ENDED, EfiStore, FORMAT, FORMAT_FILE, MANIFEST, NVRAM,
    README, README_FILE, RECEIVED, SCRIPT, SCRIPT_FILE, SIGNATURE, SeriesDir, chunk_path,
    list_file, stamp,
};
pub use list::{ListError, PieceList, piece_size};
pub use manifest::{DiskInfo, LeftOut, Manifest, ManifestError, Received, SeriesInfo};
pub use seal::{DOMAIN, signature_from_der, signature_to_der};
