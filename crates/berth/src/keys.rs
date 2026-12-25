//! The keys on this device. Each fleet gets keys of its own, so two fleets cannot tell that they
//! have the same user.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use berth_auth::{Signer as _, SoftwareKey};
use berth_client::{Context, ContextStore, KeyKind, KeyRef, load_key, save_key};
use berth_fleet_core::{Assurance, Roster};
use berth_types::{DeviceId, FleetId, Name};

use crate::exit::usage;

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

/// Saving a context under a name that is in use would lose the way to another key.
pub fn check_name(contexts: &ContextStore, name: &Name, option: &str) -> anyhow::Result<()> {
    if contexts.list()?.iter().any(|context| context.name == *name) {
        return Err(usage(format!(
            "there is a context {name}; choose another {option}"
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

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_host_name_becomes_a_name() {
        let name = |text| as_name(text).map(|name| name.to_string());
        assert_eq!(name("Attic.example.org").as_deref(), Some("attic"));
        assert_eq!(name("my_laptop-").as_deref(), Some("my-laptop"));
        assert_eq!(name("..."), None);
    }
}
