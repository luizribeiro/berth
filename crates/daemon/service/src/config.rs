//! What a node must know before it has an API, and what bounds a roostd that was taken over.
//! Everything else is an API object.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Read},
    net::{IpAddr, SocketAddr},
    path::{Component, Path, PathBuf},
};

use roost_api::HostConfigView;
use roost_auth::PublicKey;
use roost_spec::validate_limits;
use roost_types::{BackupRoot, GiB, LogLevel, Name, SettingLimits};
use serde::{Deserialize, de::DeserializeOwned};

/// In bytes. Longer files are refused before they are parsed.
pub const MAX_LEN: u64 = 64 << 10;

/// The file `node.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NodeConfig {
    /// The host's name when absent. Has no effect after the first start.
    pub name: Option<Name>,
    pub listen: ListenConfig,
    /// Storage pools may only be in these directories.
    pub storage_roots: Vec<PathBuf>,
    /// Where this node may keep backups, by the name that commands use.
    pub backup_roots: BTreeMap<Name, BackupRoot>,
    /// Unix user ids that may do everything on this node.
    pub local_admins: BTreeSet<u32>,
    /// Objects that this file declares may be written by the converger.
    pub manifest: Option<PathBuf>,
    /// For every VM on this node, whatever the fleet allows. Whoever owns the machine has the last
    /// word about it, so no API changes them.
    #[doc(alias = "node.limits")]
    pub limits: SettingLimits,
    /// What roostd says about itself. `info` when absent.
    pub log: Option<LogLevel>,
    pub fleet: FleetConfig,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ListenConfig {
    /// For other nodes and for clients. Without it the node only dials out. It is then reached
    /// through a relay, and by the nodes that it is connected to.
    pub iroh: Option<SocketAddr>,
}

/// How the node gets into a fleet. A node that is in one already ignores this.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct FleetConfig {
    /// Make these users the administrators of a new fleet.
    pub admins: BTreeMap<Name, AdminKeys>,
    /// Join the fleet that issued the invite in this file.
    pub join_token_file: Option<PathBuf>,
    /// Addresses of relays, by host name, so that no public DNS is needed to reach them.
    pub host_hints: BTreeMap<String, Vec<IpAddr>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdminKeys {
    /// Signs changes of the roster.
    pub authority: PublicKey,
    /// Sign the user's requests.
    #[serde(default)]
    pub devices: BTreeMap<Name, PublicKey>,
}

/// The file `roost.seed`, which gives the appliance its configuration on the first start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Seed {
    pub node: NodeConfig,
    pub join_token: Option<JoinToken>,
}

/// An invite. Whoever has it can join the fleet once.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct JoinToken(String);

impl JoinToken {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for JoinToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JoinToken(..)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read the file")]
    Io(#[from] io::Error),
    #[error("longer than {MAX_LEN} bytes")]
    TooLong,
    /// Never quotes the file, which can hold an invite.
    #[error("line {line}: {message}")]
    Syntax { line: usize, message: String },
    #[error("{field}: {message}")]
    Invalid { field: String, message: String },
}

fn invalid(field: &str, message: &str) -> ConfigError {
    ConfigError::Invalid {
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

impl NodeConfig {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self = parse(text)?;
        config.check()?;
        Ok(config)
    }

    /// Without a file, the node has the defaults: nobody but its own administrator gets in.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read(path)?)
    }

    /// Losing an explicitly selected file must never lift a node's limits.
    pub fn load_required(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read_file(fs::File::open(path)?)?)
    }

    /// Shown in the API, so the effect of the file can be compared with a declaration of it.
    pub fn view(&self) -> HostConfigView {
        let text = |path: &PathBuf| path.display().to_string();
        HostConfigView {
            name: self.name.clone(),
            listen: self.listen.iroh,
            storage_roots: self.storage_roots.iter().map(text).collect(),
            backup_roots: self.backup_roots.clone(),
            local_admins: self.local_admins.clone(),
            manifest: self.manifest.as_ref().map(text),
            limits: self.limits.clone(),
            log: self.log,
            fleet_admins: self.fleet.admins.keys().cloned().collect(),
            join_token_file: self.fleet.join_token_file.as_ref().map(text),
            host_hints: self.fleet.host_hints.clone(),
        }
    }

    fn check(&self) -> Result<(), ConfigError> {
        if !self.storage_roots.iter().all(|root| is_plain(root)) {
            return Err(invalid("storageRoots", PLAIN));
        }
        for (name, root) in &self.backup_roots {
            if !is_plain(Path::new(&root.path)) {
                return Err(invalid(&format!("backupRoots.{name}.path"), PLAIN));
            }
            if root.per_vm == 0 || root.size_gib == Some(GiB(0)) {
                let message = "no backup would fit into it";
                return Err(invalid(&format!("backupRoots.{name}"), message));
            }
        }
        if !self.manifest.iter().all(|path| is_plain(path)) {
            return Err(invalid("manifest", PLAIN));
        }
        if !self.fleet.join_token_file.iter().all(|path| is_plain(path)) {
            return Err(invalid("fleet.joinTokenFile", PLAIN));
        }
        if !self.fleet.admins.is_empty() && self.fleet.join_token_file.is_some() {
            return Err(invalid("fleet", ONE_WAY));
        }
        if let Err(errors) = validate_limits(&self.limits)
            && let Some(error) = errors.first()
        {
            return Err(invalid(&format!("limits.{}", error.path), &error.message));
        }
        Ok(())
    }
}

impl Seed {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let seed: Self = parse(text)?;
        seed.node.check()?;
        let fleet = &seed.node.fleet;
        let other_way = !fleet.admins.is_empty() || fleet.join_token_file.is_some();
        if seed.join_token.is_some() && other_way {
            return Err(invalid("joinToken", ONE_WAY));
        }
        Ok(seed)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read(path)?)
    }
}

const PLAIN: &str = "must be an absolute path without . or ..";
const ONE_WAY: &str = "a node either starts a fleet with administrators or joins one";

fn is_plain(path: &Path) -> bool {
    // `components` leaves `.` out, so the text has to match too.
    let rebuilt: PathBuf = path.components().collect();
    path.is_absolute()
        && path.components().all(|part| part != Component::ParentDir)
        && rebuilt.as_os_str() == path.as_os_str()
}

fn read(path: &Path) -> Result<String, ConfigError> {
    let file = match fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        file => file?,
    };
    read_file(file)
}

fn read_file(file: fs::File) -> Result<String, ConfigError> {
    let mut text = String::new();
    file.take(MAX_LEN + 1).read_to_string(&mut text)?;
    Ok(text)
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, ConfigError> {
    if text.len() as u64 > MAX_LEN {
        return Err(ConfigError::TooLong);
    }
    toml::from_str(text).map_err(|error| {
        let before = error.span().and_then(|span| text.get(..span.start));
        ConfigError::Syntax {
            line: before.unwrap_or_default().matches('\n').count() + 1,
            message: without_secrets(error.message()),
        }
    })
}

/// The parser quotes what it found in a wrong place. That can be an invite, or a part of one.
fn without_secrets(message: &str) -> String {
    const LONGEST_NAME: usize = 24;
    let is_token = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    let words = message.split_inclusive(|c| !is_token(c));
    let shown = words.map(|word| {
        let token = word.trim_end_matches(|c| !is_token(c));
        match token.len() > LONGEST_NAME {
            true => format!("...{}", &word[token.len()..]),
            false => word.to_owned(),
        }
    });
    shown.collect()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The generator of P-256 and its double, whose private keys are 1 and 2.
    const AUTHORITY: &str = "A2sX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKW";
    const LAPTOP: &str = "A3zyexiNA09-ilI4AwS1GsPAiWnid_IbNaYLSPxHZpl4";

    fn error(result: Result<impl fmt::Debug, ConfigError>) -> String {
        result.unwrap_err().to_string()
    }

    #[test]
    fn catalogue_settings() {
        let schema = schemars::schema_for!(NodeConfig);
        let expected = serde_json::to_string_pretty(&schema).unwrap() + "\n";
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/config.schema.json");
        if std::env::var("ROOST_UPDATE_MATRIX").as_deref() == Ok("1") {
            fs::write(file, &expected).unwrap();
        }
        assert!(
            fs::read_to_string(file).unwrap() == expected,
            "run `just schema`"
        );
    }

    #[test]
    fn every_setting_can_be_given() {
        let text = format!(
            r#"
            name = "attic"
            storageRoots = ["/srv/vms"]
            localAdmins = [1000]
            manifest = "/etc/roost/manifest.json"
            log = "debug"
            listen.iroh = "0.0.0.0:7845"

            [backupRoots.usb]
            path = "/mnt/usb/roost"

            [backupRoots.vault]
            path = "/mnt/vault"
            sizeGib = 2000
            perVm = 5
            minAgeDays = 30

            [limits.agent]
            install = ["off"]

            [limits.vm]
            vcpus = 8
            cpuWeight = 200
            memoryMib = 16384
            diskGib = 200
            ttlSeconds = 86400

            [limits.perNode]
            vms = 8
            vcpus = 16
            memoryMib = 32768
            diskGib = 500

            [fleet.admins.alice]
            authority = "{AUTHORITY}"
            devices.laptop = "{LAPTOP}"

            [fleet.hostHints]
            "relay.example.net" = ["192.0.2.1", "2001:db8::1"]
            "#
        );
        let config = NodeConfig::parse(&text).unwrap();
        let alice = &config.fleet.admins[&"alice".parse().unwrap()];
        assert_eq!(alice.authority.to_string(), AUTHORITY);
        assert_eq!(
            alice.devices[&"laptop".parse().unwrap()].to_string(),
            LAPTOP
        );

        let view = serde_json::to_value(config.view()).unwrap();
        assert_eq!(
            view,
            serde_json::json!({
                "name": "attic",
                "listen": "0.0.0.0:7845",
                "storageRoots": ["/srv/vms"],
                "backupRoots": {
                    "usb": { "path": "/mnt/usb/roost", "perVm": 3, "minAgeDays": 14 },
                    "vault": {
                        "path": "/mnt/vault", "sizeGib": 2000, "perVm": 5, "minAgeDays": 30,
                    },
                },
                "localAdmins": [1000],
                "manifest": "/etc/roost/manifest.json",
                "log": "debug",
                "limits": {
                    "agent": { "install": ["off"] },
                    "vm": {
                        "vcpus": 8, "cpuWeight": 200, "memoryMib": 16384, "diskGib": 200,
                        "ttlSeconds": 86400,
                    },
                    "perNode": {
                        "vms": 8, "vcpus": 16, "memoryMib": 32768, "diskGib": 500,
                    },
                },
                "fleetAdmins": ["alice"],
                "joinTokenFile": null,
                "hostHints": { "relay.example.net": ["192.0.2.1", "2001:db8::1"] },
            })
        );
    }

    #[test]
    fn required_node_config_never_defaults_if_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("node.toml");
        assert!(NodeConfig::load_required(&file).is_err());
        fs::write(&file, "limits.vm.vcpus = 2").unwrap();
        assert_eq!(
            NodeConfig::load_required(&file).unwrap(),
            NodeConfig::load(&file).unwrap()
        );
        fs::write(&file, "limits.vm.vcpus = 0").unwrap();
        assert!(NodeConfig::load_required(&file).is_err());
    }

    #[test]
    fn a_missing_file_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config = NodeConfig::load(&dir.path().join("node.toml")).unwrap();
        assert_eq!(config, NodeConfig::default());
        assert_eq!(config.listen.iroh, None);
        assert!(config.local_admins.is_empty() && config.fleet.admins.is_empty());
    }

    #[test]
    fn a_node_has_one_way_into_a_fleet() {
        let admins = format!("fleet.admins.alice.authority = \"{AUTHORITY}\"\n");
        let file = "fleet.joinTokenFile = \"/run/secrets/token\"\n";
        assert!(NodeConfig::parse(&admins).is_ok());
        assert!(NodeConfig::parse(file).is_ok());
        assert!(error(NodeConfig::parse(&(admins.clone() + file))).starts_with("fleet: "));

        let token = "joinToken = \"i\"\n";
        assert!(Seed::parse(token).is_ok());
        for node in [&*admins, file] {
            let seed = format!("{token}node.{node}");
            assert!(
                error(Seed::parse(&seed)).starts_with("joinToken: "),
                "{seed}"
            );
        }
    }

    #[test]
    fn paths_are_absolute_and_plain() {
        for bad in ["srv", "./srv", "/srv/../etc", "/srv/./vms", "/srv//vms", ""] {
            let root = NodeConfig::parse(&format!("storageRoots = [\"{bad}\"]"));
            assert!(error(root).starts_with("storageRoots: "), "{bad}");
            let manifest = NodeConfig::parse(&format!("manifest = \"{bad}\""));
            assert!(error(manifest).starts_with("manifest: "), "{bad}");
            let root = NodeConfig::parse(&format!("backupRoots.usb.path = \"{bad}\""));
            assert!(error(root).starts_with("backupRoots.usb.path: "), "{bad}");
        }
        assert!(NodeConfig::parse("storageRoots = [\"/\", \"/srv/vms\"]").is_ok());
    }

    /// A limit that the node cannot keep would be a promise.
    #[test]
    fn a_limit_that_makes_no_sense_or_is_unknown_is_refused() {
        let message = error(NodeConfig::parse("limits.vm.memoryMib = 8"));
        assert!(message.starts_with("limits.vm.memoryMib: "), "{message}");
        let message = error(NodeConfig::parse("limits.perNode.vms = 0"));
        assert!(message.starts_with("limits.perNode.vms: "), "{message}");
        for unknown in ["limits.vm.gpus = 1", "limits.vms = 4"] {
            let message = error(NodeConfig::parse(unknown));
            assert!(message.contains("unknown field"), "{message}");
        }
    }

    #[test]
    fn unknown_settings_are_refused_with_their_line() {
        let message = error(NodeConfig::parse("name = \"attic\"\nlabels = {}\n"));
        assert!(
            message.starts_with("line 2: unknown field `labels`"),
            "{message}"
        );
    }

    #[test]
    fn an_invite_never_gets_into_a_message() {
        let secret = "roost-invite-AAAA-supersecret_AAAA";
        let seed = Seed::parse(&format!("joinToken = \"{secret}\"")).unwrap();
        assert_eq!(seed.join_token.as_ref().unwrap().expose(), secret);
        assert!(!format!("{seed:?}").contains(secret));
        for broken in [
            format!("joinToken = \"{secret}\" x"),
            format!("joinToken = \"{secret}"),
            format!("joinToken = {secret}"),
            format!("joinToken = [\"{secret}\"]"),
            format!("node = \"{secret}\""),
            format!("node.name = \"{secret}\""),
            format!("{secret} = 1"),
            format!("[node.{secret}]"),
        ] {
            let message = error(Seed::parse(&broken));
            assert!(!message.contains("supersecret"), "{message}");
        }
    }

    #[test]
    fn long_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        fs::write(&path, "#".repeat(200 << 10)).unwrap();
        let result = NodeConfig::load(&path);
        assert!(matches!(result, Err(ConfigError::TooLong)), "{result:?}");
    }

    proptest! {
        #[test]
        fn no_text_makes_the_parser_panic(text in "\\PC{0,64}", tail in "[\\[\\]a-zA-Z=\"/.\n{} ]{0,64}") {
            let _ = NodeConfig::parse(&text);
            let _ = Seed::parse(&tail);
            let _ = NodeConfig::parse(&format!("{tail}\n{text}"));
        }
    }
}
