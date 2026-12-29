//! The keys on this device. Each fleet gets keys of its own, so two fleets cannot tell that they
//! have the same user.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use roost_auth::{PolicyKind, Signer, SoftwareKey};
use roost_client::{
    Client, ClientError, Context, ContextStore, KeyKind, KeyRef, load_key, save_key,
};
use roost_fleet_core::{Assurance, Roster};
use roost_types::{DeviceId, FleetId, Name, UniqueName};

use crate::exit::{not_found, usage};

/// A context that knows the key and not the fleet's nodes yet.
pub fn context(name: Name, fleet: FleetId, user: Name, kind: KeyKind, file: PathBuf) -> Context {
    Context {
        name,
        fleet,
        signer: KeyRef { kind, file },
        user,
        nodes: Vec::new(),
        relays: Vec::new(),
        authorities: Vec::new(),
        home: None,
        members: Vec::new(),
    }
}

fn directory(contexts: &ContextStore) -> PathBuf {
    contexts.dir().join("keys")
}

pub fn authority_file(contexts: &ContextStore, fleet: &FleetId) -> PathBuf {
    directory(contexts).join(format!("authority-{fleet}.pem"))
}

pub fn device_file(contexts: &ContextStore, fleet: &FleetId) -> PathBuf {
    directory(contexts).join(format!("device-{fleet}.pem"))
}

/// Whether Roost made the file, and so may delete it.
pub fn is_ours(contexts: &ContextStore, file: &Path) -> bool {
    file.parent() == Some(&directory(contexts))
}

/// Makes a key and saves it before anybody hears of it. A key that is there already is used again,
/// so a command that was interrupted can be repeated. Returns whether the key is new.
pub fn make_or_load(file: &Path) -> anyhow::Result<(SoftwareKey, bool)> {
    if file.try_exists()? {
        return Ok((load_key(file)?, false));
    }
    let key = SoftwareKey::generate(&mut rand::rng());
    save_key(file, &key).with_context(|| format!("saving the key {}", file.display()))?;
    Ok((key, true))
}

/// Copies a key to where Roost keeps them. Returns whether it was not there yet.
pub fn keep(file: &Path, key: &SoftwareKey) -> anyhow::Result<bool> {
    if !file.try_exists()? {
        save_key(file, key)?;
        return Ok(true);
    }
    if load_key(file)?.public() != key.public() {
        bail!("{} has another key for this fleet", file.display());
    }
    Ok(false)
}

/// Saving a context under a name that is in use would lose the way to another key.
pub fn check_name(contexts: &ContextStore, name: &Name, option: &str) -> anyhow::Result<()> {
    if contexts.list()?.iter().any(|context| context.name == *name) {
        return Err(usage(format!(
            "there is a context {name}; choose another {option}"
        )));
    }
    if ["local", "system"].contains(&name.as_str()) {
        return Err(usage(format!(
            "{name} stands for a node on this machine; choose another {option}"
        )));
    }
    Ok(())
}

pub fn check_member(roster: &Roster, key: &SoftwareKey, user: &Name) -> anyhow::Result<()> {
    let id = DeviceId::from_digest(&key.public().digest());
    match roster.policy().device(&id) {
        Some((_, device)) if device.spec.user == *user && !device.revoked => Ok(()),
        _ => bail!("the fleet does not have this device of the user {user}"),
    }
}

#[derive(Clone, Debug, Default, clap::Args)]
pub struct AuthorityOption {
    /// The file of the fleet's authority key, for example on the medium where you keep it. The
    /// one that `roost fleet init` made when absent.
    #[arg(long, value_name = "FILE")]
    authority_key: Option<PathBuf>,
}

impl AuthorityOption {
    /// `None` when the key is neither named nor on this device.
    pub fn find(
        &self,
        contexts: &ContextStore,
        roster: &Roster,
    ) -> anyhow::Result<Option<SoftwareKey>> {
        let usual = authority_file(contexts, &roster.fleet_id());
        let file = match &self.authority_key {
            Some(file) => file,
            None if usual.try_exists()? => &usual,
            None => return Ok(None),
        };
        let key = load_key(file)?;
        if !roster.authorities().contains_key(&key.public()) {
            bail!("{} is not an authority of this fleet", file.display());
        }
        Ok(Some(key))
    }

    pub fn load(&self, contexts: &ContextStore, roster: &Roster) -> anyhow::Result<SoftwareKey> {
        let found = self.find(contexts, roster)?;
        found.ok_or_else(|| {
            usage("this needs the fleet's authority key; say with --authority-key FILE where it is")
        })
    }

    /// The key that approves a new one. An authority may approve anything, and a device only more
    /// keys of its own user.
    pub fn approver(
        &self,
        contexts: &ContextStore,
        client: &Client,
        roster: &Roster,
    ) -> anyhow::Result<SoftwareKey> {
        if let Some(key) = self.find(contexts, roster)? {
            return Ok(key);
        }
        let device = client.context().map(|context| &context.signer);
        match device.filter(|signer| signer.kind == KeyKind::Device) {
            Some(signer) => Ok(signer.load()?),
            None => Err(usage(
                "somebody must approve the new key; say with --authority-key FILE where the \
                 fleet's authority key is",
            )),
        }
    }
}

/// The user or role that has the name now. What is signed names it so that no later one of that
/// name is meant.
pub fn named(roster: &Roster, kind: PolicyKind, name: &Name) -> anyhow::Result<UniqueName> {
    let found = roster.policy().unique(kind, name);
    found.ok_or_else(|| {
        not_found(format!(
            "there is no {kind} {name} yet; create it with `roost access {kind} set {name}`"
        ))
    })
}

pub fn protection(assurance: Assurance) -> &'static str {
    match assurance {
        Assurance::Software => "software root key",
        Assurance::Hardware => "hardware root key",
    }
}

/// The name of this device, from its host name.
pub fn device_name() -> anyhow::Result<Name> {
    let uname = rustix::system::uname();
    let host = uname.nodename().to_string_lossy();
    as_name(&host).ok_or_else(|| usage("the host name is not usable; give this device a name"))
}

/// The closest valid name.
pub fn as_name(text: &str) -> Option<Name> {
    let first = text.split('.').next()?.to_ascii_lowercase();
    let allowed = |c: char| if c.is_ascii_alphanumeric() { c } else { '-' };
    let name: String = first.chars().map(allowed).take(63).collect();
    name.trim_matches('-').parse().ok()
}

/// The user that the environment names, if the fleet could have such a user.
pub fn user_name() -> Option<Name> {
    as_name(&std::env::var("USER").ok()?)
}

/// Deletes a key that Roost made. Whoever has a copy of the disk may still have it.
pub fn delete(contexts: &ContextStore, file: &Path) -> Result<bool, ClientError> {
    if !is_ours(contexts, file) {
        return Ok(false);
    }
    match std::fs::remove_file(file) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_key_is_made_once_and_only_its_owner_can_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("keys/device.pem");
        let (key, new) = make_or_load(&file).unwrap();
        assert!(new);
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let (again, new) = make_or_load(&file).unwrap();
        assert!(!new);
        assert_eq!(again.public(), key.public());

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(make_or_load(&file).is_err());
    }

    #[test]
    fn only_keys_that_roost_made_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let contexts = ContextStore::new(dir.path().join("roost"));
        let ours = device_file(&contexts, &FleetId::new([1; 16]));
        make_or_load(&ours).unwrap();
        let other = dir.path().join("mine.pem");
        make_or_load(&other).unwrap();
        assert!(!delete(&contexts, &other).unwrap());
        assert!(delete(&contexts, &ours).unwrap());
        assert!(!delete(&contexts, &ours).unwrap());
        assert!(other.exists());
    }

    #[test]
    fn no_new_fleet_is_called_like_a_node_on_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let contexts = ContextStore::new(dir.path());
        let check = |name: &str| check_name(&contexts, &name.parse().unwrap(), "--name");
        for name in ["local", "system"] {
            let error = check(name).unwrap_err().to_string();
            assert!(error.contains("choose another --name"), "{error}");
        }
        assert!(check("home").is_ok());
    }

    #[test]
    fn a_host_name_becomes_a_name() {
        let name = |text| as_name(text).map(|name| name.to_string());
        assert_eq!(name("Attic.example.org").as_deref(), Some("attic"));
        assert_eq!(name("my_laptop-").as_deref(), Some("my-laptop"));
        assert_eq!(name("..."), None);
    }
}
