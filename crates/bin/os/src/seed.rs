//! Splits `roost.seed` into the files that the node reads. No message quotes it, because an invite is
//! a secret until it is used.

use std::{fs, io::Write as _, os::unix::fs::OpenOptionsExt as _, path::Path};

use anyhow::{Context as _, anyhow, bail};
use roost_fleet_core::InviteToken;
use roost_service::Seed;
use toml::{Table, Value};

/// What `node.toml` calls the file with the invite.
const JOIN_TOKEN: &str = "join-token";

#[derive(Debug, PartialEq, Eq)]
struct Parts {
    node: String,
    join_token: Option<String>,
}

/// Writes `node.toml` and, if there is an invite, `join-token` into `directory`. The node finds the
/// invite in `$SEED_STATE`.
#[doc(alias = "node.seed")]
pub fn split(file: &Path, directory: &Path) -> anyhow::Result<()> {
    let state = std::env::var("SEED_STATE").context("SEED_STATE is not set")?;
    // Checks the length too.
    let seed = Seed::load(file)?;
    let text = fs::read_to_string(file)?;
    check_place(&seed)?;
    let parts = parts(&seed, &text, &state)?;
    write(&directory.join("node.toml"), &parts.node)?;
    if let Some(token) = &parts.join_token {
        write(&directory.join(JOIN_TOKEN), token)?;
    }
    Ok(())
}

/// On another host, root makes these files and directories. Here nobody can, and the node would only
/// say so much later.
fn check_place(seed: &Seed) -> anyhow::Result<()> {
    let node = &seed.node;
    if !node.storage_roots.is_empty() {
        bail!("node.storageRoots: the appliance keeps everything on its own disk");
    }
    if !node.backup_roots.is_empty() {
        bail!("node.backupRoots: the appliance cannot mount another disk for them yet");
    }
    if node.manifest.is_some() {
        bail!("node.manifest: there is no such file in the appliance");
    }
    if node.fleet.join_token_file.is_some() {
        bail!("node.fleet.joinTokenFile: put the invite itself into joinToken");
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    let mut options = fs::OpenOptions::new();
    let options = options.write(true).create_new(true).mode(0o600);
    let writing = || format!("writing {}", path.display());
    let mut file = options.open(path).with_context(writing)?;
    file.write_all(text.as_bytes()).with_context(writing)
}

fn parts(seed: &Seed, text: &str, state: &str) -> anyhow::Result<Parts> {
    // The settings as they were written, so that roostd reads the same ones that were checked.
    let mut table: Table = toml::from_str(text).map_err(|_| anyhow!("it is not TOML"))?;
    let mut node = match table.remove("node") {
        Some(Value::Table(node)) => node,
        _ => Table::new(),
    };
    let join_token = match &seed.join_token {
        Some(token) => {
            let token = token.expose();
            let not_an_invite = |error| anyhow!("joinToken: {error}");
            token.parse::<InviteToken>().map_err(not_an_invite)?;
            let fleet = node.entry("fleet").or_insert_with(|| Table::new().into());
            let fleet = fleet.as_table_mut().context("node.fleet is not a table")?;
            fleet.insert(
                "joinTokenFile".into(),
                format!("{state}/{JOIN_TOKEN}").into(),
            );
            Some(token.to_owned())
        }
        None => None,
    };
    Ok(Parts {
        node: toml::to_string(&node)?,
        join_token,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_auth::{Signed, Signer as _, SoftwareKey};
    use roost_fleet_core::{InviteGrant, InviteKind, NodeAddr, SecretBytes};
    use roost_service::NodeConfig;
    use roost_types::{FleetId, NodeId, UnixMillis};

    use super::*;

    fn invite() -> String {
        let mut scalar = [0; 32];
        scalar[31] = 1;
        let key = SoftwareKey::from_secret(&scalar).unwrap();
        let grant = InviteGrant {
            fleet: FleetId::new([7; 16]),
            id: InviteGrant::id_of(&key.public()),
            kind: InviteKind::Node {
                labels: Default::default(),
                pools: Default::default(),
                explicit_only: false,
            },
            key: key.public(),
            not_after: UnixMillis(1),
        };
        let token = InviteToken {
            grant: Signed::sign(&grant, &key).unwrap(),
            secret: SecretBytes::new(vec![1; 32]),
            home: NodeAddr {
                node: NodeId::new([1; 16]),
                transport_key: [1; 32],
                direct: Vec::new(),
                relays: Vec::new(),
            },
            relays: Vec::new(),
        };
        token.to_text().to_string()
    }

    fn read(text: &str) -> anyhow::Result<Parts> {
        parts(&Seed::parse(text)?, text, "/state")
    }

    #[test]
    fn the_node_reads_what_the_seed_says() {
        let token = invite();
        let text = format!(
            "joinToken = \"{token}\"\n[node]\nname = \"attic\"\nlocalAdmins = [1000]\n\
             fleet.hostHints.\"relay.example.net\" = [\"192.0.2.1\"]\n"
        );
        let parts = read(&text).unwrap();
        assert_eq!(parts.join_token.as_deref(), Some(token.as_str()));
        let mut expected = Seed::parse(&text).unwrap().node;
        expected.fleet.join_token_file = Some("/state/join-token".into());
        assert_eq!(NodeConfig::parse(&parts.node).unwrap(), expected);
        assert!(!parts.node.contains(&token));
    }

    #[test]
    fn what_nobody_can_put_into_the_appliance_is_refused() {
        let refused = |text: &str| {
            let refused = check_place(&Seed::parse(text).unwrap());
            refused.unwrap_err().to_string()
        };
        for (setting, value) in [
            ("node.storageRoots", "[\"/srv/vms\"]"),
            ("node.backupRoots", "{ usb.path = \"/mnt/usb\" }"),
            ("node.manifest", "\"/etc/roost/manifest.json\""),
            ("node.fleet.joinTokenFile", "\"/run/secrets/invite\""),
        ] {
            let message = refused(&format!("{setting} = {value}"));
            assert!(message.starts_with(&format!("{setting}: ")), "{message}");
        }
        check_place(&Seed::parse("node.name = \"attic\"").unwrap()).unwrap();
    }

    #[test]
    fn a_seed_may_be_empty() {
        let nothing = Parts {
            node: String::new(),
            join_token: None,
        };
        assert_eq!(read("").unwrap(), nothing);
    }

    #[test]
    fn a_damaged_invite_is_found_before_it_is_used() {
        let token = invite();
        let cut = &token[..token.len() - 5];
        for bad in ["", "roost-invite-", cut, &format!("{token} x")] {
            let refused = read(&format!("joinToken = \"{bad}\""))
                .unwrap_err()
                .to_string();
            assert!(refused.starts_with("joinToken: "), "{refused}");
            assert!(bad.len() < 20 || !refused.contains(bad), "{refused}");
        }
    }

    #[test]
    fn the_files_are_for_root_only_and_never_replaced() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("node.toml");
        write(&path, "x").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        write(&path, "y").unwrap_err();
    }

    proptest! {
        #[test]
        fn whatever_is_accepted_means_the_same_to_roostd(
            name in "[a-z][a-z0-9-]{0,10}[a-z0-9]",
            admins in prop::collection::btree_set(any::<u32>(), 0..4),
        ) {
            let text = format!("node.name = \"{name}\"\nnode.localAdmins = {admins:?}")
                .replace('{', "[").replace('}', "]");
            let parts = read(&text).unwrap();
            let node = NodeConfig::parse(&parts.node).unwrap();
            prop_assert_eq!(node, Seed::parse(&text).unwrap().node);
        }
    }
}
