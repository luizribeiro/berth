//! The two keys of a node, made at its first start.

use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, bail};
use berth_auth::SoftwareKey;
use berth_hostfx::Paths;
use zeroize::Zeroizing;

/// No key is longer.
const MAX_LEN: u64 = 4 << 10;

pub struct NodeKeys {
    pub signer: SoftwareKey,
    /// The public half of the transport's key.
    pub transport: [u8; 32],
    pub secret: Zeroizing<[u8; 32]>,
}

pub fn load_or_create(paths: &Paths) -> anyhow::Result<NodeKeys> {
    let signer = key(&paths.node_key(), || {
        let key = SoftwareKey::generate(&mut rand::rng());
        Ok(Zeroizing::new(key.to_pem()?.as_bytes().to_vec()))
    })?;
    let transport = key(&paths.transport_key(), || {
        Ok(Zeroizing::new(rand::random::<[u8; 32]>().to_vec()))
    })?;
    let pem = std::str::from_utf8(&signer).context("the key of the node is not text")?;
    let secret: Zeroizing<[u8; 32]> = Zeroizing::new(
        (transport.as_slice().try_into()).context("the transport key does not have 32 bytes")?,
    );
    Ok(NodeKeys {
        signer: SoftwareKey::from_pem(pem)?,
        transport: berth_transport_iroh::endpoint_key(&secret),
        secret,
    })
}

fn key(
    path: &Path,
    create: impl FnOnce() -> anyhow::Result<Zeroizing<Vec<u8>>>,
) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    match File::open(path) {
        Ok(file) => read(file).with_context(|| format!("reading {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = create()?;
            write(path, &key).with_context(|| format!("writing {}", path.display()))?;
            Ok(key)
        }
        Err(error) => Err(error).with_context(|| format!("opening {}", path.display())),
    }
}

fn read(file: File) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let metadata = file.metadata()?;
    if metadata.mode() & 0o077 != 0 {
        bail!("other users may read this key");
    }
    let mut key = Zeroizing::new(Vec::new());
    file.take(MAX_LEN).read_to_end(&mut key)?;
    Ok(key)
}

/// The key gets its name only once it is whole, because a new key is a new node.
fn write(path: &Path, key: &[u8]) -> anyhow::Result<()> {
    let unfinished = path.with_extension("new");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&unfinished)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(key)?;
    file.sync_all()?;
    fs::rename(&unfinished, path)?;
    let directory = path.parent().context("a key without a directory")?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_keeps_its_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("node.key");
        let made = key(&path, || Ok(Zeroizing::new(b"secret".to_vec()))).unwrap();
        let read = key(&path, || panic!("the key is there")).unwrap();
        assert_eq!(made, read);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_key_that_others_can_read_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("node.key");
        fs::write(&path, "secret").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(key(&path, || panic!("the key is there")).is_err());
    }
}
