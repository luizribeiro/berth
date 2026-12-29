use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File},
    io::{self, Read, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use roost_auth::{PublicKey, SignerId, SoftwareKey};
use roost_fleet_core::{NodeAddr, NodeRecord, RelayRecord, Removed, Roster};
use roost_types::{Epoch, FleetId, Name, NodeId, ParseError};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::{
    ClientError, Destination, RequestSigner,
    route::{extend, rolled_back},
    select::check_system,
};

/// Larger than any context or key, and small enough to read at once.
const MAX_FILE: u64 = 1 << 20;

/// A fleet this device may use, and what it trusted when it logged in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    pub name: Name,
    pub fleet: FleetId,
    pub signer: KeyRef,
    pub user: Name,
    pub nodes: Vec<NodeAddr>,
    pub relays: Vec<RelayRecord>,
    pub authorities: Vec<PublicKey>,
    /// Absent, like `members`, until this device has seen a roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<NodeId>,
    /// What the roster says about the nodes, and none of them can say of itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<NodeRecord>,
}

impl Context {
    /// Takes over what a roster that was verified for this fleet says.
    pub fn update(&mut self, roster: &Roster) -> Result<(), ClientError> {
        if roster.fleet_id() != self.fleet {
            return Err(ClientError::Context(format!(
                "the roster is of fleet {}, not {}",
                roster.fleet_id(),
                self.fleet
            )));
        }
        self.nodes = roster
            .nodes()
            .map(|node| crate::node_address(roster, node))
            .collect();
        self.relays = roster.relays().cloned().collect();
        self.authorities = roster.authorities().keys().copied().collect();
        self.home = Some(roster.home());
        self.members = roster.nodes().cloned().collect();
        Ok(())
    }

    /// Loads the key that signs for this context.
    pub fn signer(&self) -> Result<RequestSigner, ClientError> {
        let key = Arc::new(self.signer.load()?);
        Ok(match self.signer.kind {
            KeyKind::Device => RequestSigner::device(self.fleet, key),
            KeyKind::Token => RequestSigner::token(self.fleet, key),
        })
    }
}

/// Where the private key is. The key itself never appears in a context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyRef {
    pub kind: KeyKind,
    pub file: PathBuf,
}

/// The same key would have another id as a device than as a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyKind {
    Device,
    Token,
}

impl KeyRef {
    /// Refuses a key file that others can read.
    pub fn load(&self) -> Result<SoftwareKey, ClientError> {
        load_key(&self.file)
    }
}

pub fn load_key(path: &Path) -> Result<SoftwareKey, ClientError> {
    let invalid = |why: &dyn std::fmt::Display| {
        ClientError::Context(format!("the key {}: {why}", path.display()))
    };
    let file = File::open(path).map_err(|error| invalid(&error))?;
    let mode = file.metadata()?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(invalid(&format_args!(
            "other users can read it (mode {mode:o}); it must be 600"
        )));
    }
    let mut pem = Zeroizing::new(String::new());
    file.take(MAX_FILE).read_to_string(&mut pem)?;
    SoftwareKey::from_pem(&pem).map_err(|error| invalid(&error))
}

/// Stores a new key that only its owner can read. Never overwrites: whoever loses a key loses
/// what it opens.
pub fn save_key(path: &Path, key: &SoftwareKey) -> Result<(), ClientError> {
    let file = private_file(path, key.to_pem()?.as_bytes())?;
    file.persist_noclobber(path).map_err(|error| {
        ClientError::Context(format!("the key {}: {}", path.display(), error.error))
    })?;
    Ok(())
}

/// A complete, synced file next to `path`, readable by its owner only, ready to be renamed.
fn private_file(path: &Path, content: &[u8]) -> io::Result<NamedTempFile> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let mut file = NamedTempFile::new_in(directory)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    private_file(path, content)?.persist(path)?;
    Ok(())
}

/// A context as its file has it.
#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    context: Context,
    /// Epoch and sequence number of the newest roster that was taken over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    roster: Option<(Epoch, u64)>,
    /// What authorities removed. A roster without that can be as new as one with it, because a
    /// removal does not wait for its place in the chain.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    removed: BTreeSet<Removed>,
    /// Ways to a node that its fleet does not know of, such as a forwarded port.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    addresses: BTreeMap<NodeId, Vec<SocketAddr>>,
}

/// The contexts in the user's configuration directory.
#[derive(Clone, Debug)]
pub struct ContextStore {
    dir: PathBuf,
}

impl ContextStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn list(&self) -> Result<Vec<Context>, ClientError> {
        self.names()?.iter().map(|name| self.get(name)).collect()
    }

    /// Of every context, also of one that cannot be read.
    pub fn names(&self) -> Result<Vec<Name>, ClientError> {
        let files = match fs::read_dir(self.contexts()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            files => files?,
        };
        let mut names = Vec::new();
        for file in files {
            let name = file?.file_name();
            let name = name.to_str().and_then(|name| name.strip_suffix(".toml"));
            names.extend(name.and_then(|name| name.parse::<Name>().ok()));
        }
        names.sort();
        Ok(names)
    }

    pub fn get(&self, name: &Name) -> Result<Context, ClientError> {
        let Stored {
            mut context,
            addresses,
            ..
        } = self.read(name)?;
        for node in &mut context.nodes {
            if let Some(more) = addresses.get(&node.node) {
                extend(&mut node.direct, more);
            }
        }
        Ok(context)
    }

    /// Epoch and sequence number of the newest roster that was stored.
    pub fn seen(&self, name: &Name) -> Result<Option<(Epoch, u64)>, ClientError> {
        Ok(self.read(name)?.roster)
    }

    fn read(&self, name: &Name) -> Result<Stored, ClientError> {
        self.check_name(name.as_str())?;
        let path = self.file(name);
        let file = match File::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(self.missing(name));
            }
            file => file?,
        };
        let mut text = String::new();
        file.take(MAX_FILE).read_to_string(&mut text)?;
        let stored: Stored = toml::from_str(&text)
            .map_err(|error| ClientError::Context(format!("{}: {error}", path.display())))?;
        if stored.context.name != *name {
            return Err(ClientError::Context(format!(
                "{} is named {} inside",
                path.display(),
                stored.context.name
            )));
        }
        Ok(stored)
    }

    fn missing(&self, name: &Name) -> ClientError {
        let is_selected = matches!(
            self.current(),
            Ok(Some(Destination::Fleet(current))) if current == *name
        );
        let hint = if is_selected {
            ", which is the selected one; see `roost context list`, then `roost context use NAME`"
        } else {
            ""
        };
        ClientError::Context(format!("there is no context {name}{hint}"))
    }

    pub fn put(&self, context: &Context) -> Result<(), ClientError> {
        Destination::check_fleet_name(context.name.as_str()).map_err(ClientError::Context)?;
        self.write(&Stored {
            context: context.clone(),
            roster: None,
            removed: BTreeSet::new(),
            addresses: BTreeMap::new(),
        })
    }

    fn write(&self, stored: &Stored) -> Result<(), ClientError> {
        let text = toml::to_string(stored)
            .map_err(|error| ClientError::Context(format!("cannot be written: {error}")))?;
        Ok(replace(&self.file(&stored.context.name), text.as_bytes())?)
    }

    /// Stores what a verified roster says about the fleet. Refuses a roster that is older than one
    /// that was stored before, because a node that was removed since could offer it.
    pub fn refresh(&self, name: &Name, roster: &Roster) -> Result<(), ClientError> {
        let mut stored = self.read(name)?;
        let (epoch, seq, _) = roster.head();
        if let Some(seen) = stored.roster.filter(|seen| (epoch, seq) < *seen) {
            return Err(rolled_back(seen));
        }
        stored.context.update(roster)?;
        stored.removed.extend(roster.buried());
        let is_removed = |node: NodeId| {
            let id = SignerId::Node(node);
            stored.removed.iter().any(|removed| match removed {
                Removed::Node(removed) => *removed == node,
                Removed::Key(removed) => *removed == id,
                Removed::Invite(invite) => roster.joined_with(invite) == Some(id),
            })
        };
        stored.context.nodes.retain(|node| !is_removed(node.node));
        stored.context.members.retain(|node| !is_removed(node.id));
        stored.roster = Some((epoch, seq));
        self.write(&stored)
    }

    /// Remembers more ways to a node than its fleet knows of. A refresh keeps them.
    pub fn add_addresses(
        &self,
        name: &Name,
        node: NodeId,
        more: &[SocketAddr],
    ) -> Result<(), ClientError> {
        let mut stored = self.read(name)?;
        extend(stored.addresses.entry(node).or_default(), more);
        self.write(&stored)
    }

    /// How long ago the context was written or refreshed.
    pub fn age(&self, name: &Name) -> Result<Duration, ClientError> {
        let written = fs::metadata(self.file(name))?.modified()?;
        // A clock that was set back makes it new, not broken.
        Ok(written.elapsed().unwrap_or_default())
    }

    /// The key stays, and so does the selection: what relied on it must not go elsewhere.
    pub fn delete(&self, name: &Name) -> Result<(), ClientError> {
        self.get(name)?;
        Ok(fs::remove_file(self.file(name))?)
    }

    pub fn check(&self, chosen: &Destination) -> Result<(), ClientError> {
        self.check_name(chosen.as_str())
    }

    // A fleet file makes the intended destination ambiguous. Neither node should get the command.
    fn check_name(&self, name: &str) -> Result<(), ClientError> {
        let Err(why) = Destination::check_fleet_name(name) else {
            return Ok(());
        };
        let file = self.file(name);
        match file.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
            Ok(_) => Err(ClientError::Context(format!(
                "{}: {why}; move the file aside, log in under another name and switch to it with `roost context use NAME`",
                file.display()
            ))),
        }
    }

    /// The saved selection.
    pub fn current(&self) -> Result<Option<Destination>, ClientError> {
        let invalid = |error: &dyn std::fmt::Display| {
            ClientError::Context(format!("{}: {error}", self.current_file().display()))
        };
        let text = match fs::read_to_string(self.current_file()) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(invalid(&error)),
        };
        let current: Destination = text.trim().parse().map_err(|error: ParseError| {
            invalid(&format_args!(
                "{error}; choose again with `roost context use NAME`"
            ))
        })?;
        self.check(&current)?;
        Ok(Some(current))
    }

    pub fn set_current(&self, to: &Destination) -> Result<(), ClientError> {
        self.check(to)?;
        match to {
            Destination::Fleet(name) => {
                self.get(name)?;
            }
            Destination::Local => {}
            Destination::System => check_system()?,
        }
        Ok(replace(&self.current_file(), format!("{to}\n").as_bytes())?)
    }

    fn contexts(&self) -> PathBuf {
        self.dir.join("contexts")
    }

    fn file(&self, name: impl std::fmt::Display) -> PathBuf {
        self.contexts().join(format!("{name}.toml"))
    }

    fn current_file(&self) -> PathBuf {
        self.dir.join("current-context")
    }
}

#[cfg(test)]
mod tests {
    use roost_auth::{Signer, SignerId};
    use roost_forms::{Sample, forms};
    use roost_types::{Arch, InviteId, Labels, UnixMillis};
    use tempfile::TempDir;

    use super::*;
    use crate::select::system_is_supported;

    fn context(name: &str, key: &Path) -> Context {
        let id = NodeId::new([2; 16]);
        let sign_key = SoftwareKey::from_secret(&[4; 32]).unwrap().public();
        let relay = RelayRecord {
            name: "home".parse().unwrap(),
            url: "https://relay.example:8443".into(),
            host_hints: vec!["192.0.2.1".parse().unwrap()],
            node: None,
            disabled: false,
        };
        Context {
            name: name.parse().unwrap(),
            fleet: FleetId::new([1; 16]),
            signer: KeyRef {
                kind: KeyKind::Device,
                file: key.to_owned(),
            },
            user: "ana".parse().unwrap(),
            nodes: vec![NodeAddr {
                node: id,
                transport_key: [3; 32],
                direct: vec!["192.0.2.1:7000".parse().unwrap()],
                relays: vec![relay.clone()],
            }],
            relays: vec![relay],
            authorities: vec![sign_key],
            home: Some(id),
            members: vec![NodeRecord {
                id,
                name: "attic".parse().unwrap(),
                sign_key,
                transport_key: [3; 32],
                arch: Arch::Aarch64,
                labels: Labels([("rack".parse().unwrap(), "2".parse().unwrap())].into()),
                pools: ["vault".parse().unwrap()].into(),
                explicit_only: true,
                addrs: vec!["192.0.2.1:7000".parse().unwrap()],
                joined: UnixMillis(7),
            }],
        }
    }

    fn store() -> (TempDir, ContextStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ContextStore::new(dir.path().join("roost"));
        (dir, store)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn contexts_survive_a_round_trip_and_are_private() {
        let (_dir, store) = store();
        assert_eq!(store.list().unwrap(), []);
        let (b, a) = (context("b", Path::new("/k")), context("a", Path::new("/k")));
        store.put(&b).unwrap();
        store.put(&a).unwrap();
        assert_eq!(store.get(&b.name).unwrap(), b);
        assert_eq!(store.list().unwrap(), [a, b.clone()]);
        assert_eq!(mode(&store.file(&b.name)), 0o600);
        assert_eq!(mode(store.dir()), 0o700);
    }

    #[test]
    fn replacing_a_context_leaves_nothing_else_behind() {
        let (_dir, store) = store();
        let mut context = context("a", Path::new("/k"));
        store.put(&context).unwrap();
        context.user = "eva".parse().unwrap();
        store.put(&context).unwrap();
        assert_eq!(store.get(&context.name).unwrap(), context);
        assert_eq!(fs::read_dir(store.contexts()).unwrap().count(), 1);
    }

    fn fleet(name: &str) -> Destination {
        Destination::Fleet(name.parse().unwrap())
    }

    #[test]
    fn the_selection_outlives_its_fleet() {
        let (_dir, store) = store();
        let name: Name = "a".parse().unwrap();
        assert_eq!(store.current().unwrap(), None);
        assert!(store.set_current(&fleet("a")).is_err());
        store.put(&context("a", Path::new("/k"))).unwrap();
        let error = store.get(&"b".parse().unwrap()).unwrap_err().to_string();
        assert!(error.ends_with("there is no context b"), "{error}");
        store.set_current(&fleet("a")).unwrap();
        assert_eq!(store.current().unwrap(), Some(fleet("a")));
        store.delete(&name).unwrap();
        assert_eq!(store.current().unwrap(), Some(fleet("a")));
        let error = store.get(&name).unwrap_err().to_string();
        for part in ["there is no context a", "context list", "context use NAME"] {
            assert!(error.contains(part), "{error}");
        }
        assert!(store.delete(&name).is_err());
    }

    #[test]
    fn the_selection_is_read_as_it_was_written() {
        let (_dir, store) = store();
        store.put(&context("home", Path::new("/k"))).unwrap();
        let mut all = vec![(fleet("home"), "home\n"), (Destination::Local, "local\n")];
        if system_is_supported() {
            all.push((Destination::System, "system\n"));
        } else {
            assert!(store.set_current(&Destination::System).is_err());
        }
        for (destination, text) in all {
            store.set_current(&destination).unwrap();
            assert_eq!(fs::read_to_string(store.current_file()).unwrap(), text);
            assert_eq!(store.current().unwrap(), Some(destination));
        }
    }

    #[test]
    fn a_selection_that_cannot_be_read_is_reported() {
        let (_dir, store) = store();
        fs::create_dir_all(store.dir()).unwrap();
        for garbage in ["", "@local", "two words"] {
            fs::write(store.current_file(), garbage).unwrap();
            let error = store.current().unwrap_err().to_string();
            for part in ["current-context", "roost context use NAME"] {
                assert!(error.contains(part), "{error}");
            }
        }
        fs::write(store.current_file(), [0xff]).unwrap();
        let error = store.current().unwrap_err().to_string();
        assert!(error.contains("current-context"), "{error}");
        fs::remove_file(store.current_file()).unwrap();
        fs::create_dir(store.current_file()).unwrap();
        let error = store.current().unwrap_err().to_string();
        assert!(error.contains("current-context"), "{error}");
    }

    #[test]
    fn no_fleet_is_saved_under_a_name_of_this_machine() {
        let (_dir, store) = store();
        for name in ["local", "system"] {
            let error = store.put(&context(name, Path::new("/k"))).unwrap_err();
            assert!(error.to_string().contains("this machine"), "{error}");
        }
        assert_eq!(store.names().unwrap(), []);
    }

    #[test]
    fn a_context_with_a_name_of_this_machine_is_refused_with_its_file() {
        let (_dir, store) = store();
        fs::create_dir_all(store.contexts()).unwrap();
        for (name, here) in [
            ("local", Destination::Local),
            ("system", Destination::System),
        ] {
            store.check(&here).unwrap();
            let name: Name = name.parse().unwrap();
            fs::write(store.file(&name), "").unwrap();
            fs::write(store.current_file(), format!("{name}\n")).unwrap();
            for error in [
                store.check(&here).unwrap_err(),
                store.set_current(&here).unwrap_err(),
                store.current().unwrap_err(),
                store.get(&name).unwrap_err(),
                store.list().unwrap_err(),
            ] {
                let error = error.to_string();
                let file = format!("{name}.toml");
                for part in [file.as_str(), "this machine", "roost context use NAME"] {
                    assert!(error.contains(part), "{error}");
                }
            }
            fs::remove_file(store.file(&name)).unwrap();
            std::os::unix::fs::symlink("missing", store.file(&name)).unwrap();
            assert!(store.current().is_err());
            fs::remove_file(store.file(&name)).unwrap();
            assert_eq!(store.current().unwrap(), Some(here));
        }
    }

    #[test]
    fn a_damaged_context_is_reported_with_its_file() {
        let (_dir, store) = store();
        store.put(&context("a", Path::new("/k"))).unwrap();
        fs::rename(store.file("a"), store.file("b")).unwrap();
        for text in [None, Some("name = 1")] {
            let file = store.file("b");
            if let Some(text) = text {
                fs::write(&file, text).unwrap();
            }
            let error = store.list().unwrap_err().to_string();
            assert!(error.contains("b.toml"), "{error}");
        }
    }

    #[test]
    fn fields_of_a_newer_release_are_ignored() {
        let (_dir, store) = store();
        let context = context("a", Path::new("/k"));
        store.put(&context).unwrap();
        let file = store.file(&context.name);
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("colour = \"blue\"\n{text}")).unwrap();
        assert_eq!(store.get(&context.name).unwrap(), context);
    }

    #[test]
    fn saved_contexts_round_trip() {
        // Compared as the file has it, because TOML has less kinds of values than Rust.
        let written = |stored: &Stored| -> serde_json::Value {
            toml::from_str(&toml::to_string(stored).unwrap()).unwrap()
        };
        let mut context = context("a", Path::new("/k"));
        // One that a search for secrets does not take for a secret.
        let plain = "AgQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
        context.members[0].sign_key = plain.parse().unwrap();
        let node = context.nodes[0].node;
        let new = Stored {
            context: Context {
                home: None,
                members: Vec::new(),
                ..context.clone()
            },
            roster: None,
            removed: [].into(),
            addresses: [].into(),
        };
        let used = Stored {
            context,
            roster: Some((Epoch(1), 7)),
            removed: [
                Removed::Node(node),
                Removed::Key(SignerId::Node(node)),
                Removed::Invite(InviteId::new([4; 16])),
            ]
            .into(),
            addresses: [(node, vec!["192.0.2.7:7000".parse().unwrap()])].into(),
        };
        let samples = [("new", new), ("used", used)]
            .map(|(title, stored)| Sample::new(title, written(&stored)));
        forms!("context").check(&samples, |sample| {
            let text = toml::to_string(&sample.value).map_err(|error| error.to_string())?;
            let stored = toml::from_str(&text).map_err(|error| error.to_string())?;
            Ok(written(&stored))
        });
    }

    #[test]
    fn a_key_is_private_and_never_replaced() {
        let (dir, _) = store();
        let path = dir.path().join("keys/laptop.pem");
        let key = SoftwareKey::from_secret(&[1; 32]).unwrap();
        save_key(&path, &key).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_key(&path).unwrap().public(), key.public());

        let other = SoftwareKey::from_secret(&[2; 32]).unwrap();
        assert!(save_key(&path, &other).is_err());
        assert_eq!(load_key(&path).unwrap().public(), key.public());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_key_that_others_can_read_is_refused() {
        let (dir, _) = store();
        let path = dir.path().join("key.pem");
        save_key(&path, &SoftwareKey::from_secret(&[1; 32]).unwrap()).unwrap();
        for bad in [0o640, 0o604, 0o620] {
            fs::set_permissions(&path, fs::Permissions::from_mode(bad)).unwrap();
            let error = load_key(&path).err().unwrap().to_string();
            assert!(error.contains("must be 600"), "{error}");
        }
    }

    #[test]
    fn the_same_key_has_another_id_as_a_token() {
        let (dir, _) = store();
        let path = dir.path().join("key.pem");
        save_key(&path, &SoftwareKey::from_secret(&[1; 32]).unwrap()).unwrap();
        let mut context = context("a", &path);
        let device = context.signer().unwrap().id();
        context.signer.kind = KeyKind::Token;
        let token = context.signer().unwrap().id();
        assert!(matches!(device, SignerId::Device(_)), "{device:?}");
        assert!(matches!(token, SignerId::Token(_)), "{token:?}");
    }
}
