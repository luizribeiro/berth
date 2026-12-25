//! What the appliance says about its own system partition.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use berth_api::OsStatus;

/// A unit of the appliance writes it as root, because only root can ask dm-verity.
pub const STATUS_FILE: &str = "/run/berth-os/status.json";
const MAX_LEN: u64 = 4 << 10;

/// Only the appliance has this file.
pub fn read_status(path: &Path) -> Option<OsStatus> {
    let read = || {
        let mut text = Vec::new();
        File::open(path)?.take(MAX_LEN + 1).read_to_end(&mut text)?;
        if text.len() as u64 > MAX_LEN {
            return Err(io::Error::other("it is too long"));
        }
        Ok(serde_json::from_slice(&text)?)
    };
    match read() {
        Ok(status) => Some(status),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(%error, "cannot read {}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use berth_api::Verity;

    use super::*;

    #[test]
    fn a_status_that_is_missing_or_damaged_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        assert_eq!(read_status(&path), None);
        let good = r#"{"imageVersion":"0.1.0","bootId":"b","verity":"ok","rootReadOnly":true}"#;
        fs::write(&path, good).unwrap();
        let status = read_status(&path).unwrap();
        assert_eq!((status.verity, status.root_read_only), (Verity::Ok, true));
        let too_long = format!("{good}{}", " ".repeat(MAX_LEN as usize));
        for damaged in ["", "[]", &too_long] {
            fs::write(&path, damaged).unwrap();
            assert_eq!(read_status(&path), None);
        }
    }
}
