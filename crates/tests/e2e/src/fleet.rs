//! Fleets whose owner is the test. It talks to the API itself, so these tests need no command of
//! the CLI but the one that they are about.

use std::{collections::BTreeSet, fs, path::PathBuf, time::SystemTime};

use anyhow::{Context as _, ensure};
use roost_api::{
    ClaimFleet, CreateInvite, JoinFleet, NamePath, NewKey, NoBody, NoPath, NoQuery, NodePath,
    NodeSettings, PutKey, PutQuery, PutRequest, RelayServerSpec, RelaySpec, RelayTls, ops,
};
use roost_auth::{
    AclSpec, DeviceSpec, NodeRef, PolicyKind, Signed, Signer, SoftwareKey, Subject, TokenSpec,
    UserSpec,
};
use roost_client::{Client, ConnectOptions, Context, KeyKind, KeyRef, save_key};
use roost_fleet_core::{
    Assurance, InviteGrant, InviteKind, InviteToken, KeyBinding, KeyGrant, KeyOwner, NodeAddr,
    Roster, SecretBytes,
};
use roost_types::{Labels, Millis, Name, NodeId, UniqueName, UnixMillis};
use tempfile::TempDir;

use crate::{ClientEnv, Instance};

const HOUR: Millis = Millis(3_600_000);

/// The first administrator of every fleet here.
const OWNER: &str = "owner";

fn now() -> UnixMillis {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    UnixMillis(since.map_or(0, |since| since.as_millis().try_into().unwrap_or(u64::MAX)))
}

fn put<S>(spec: S) -> PutRequest<S> {
    PutRequest {
        labels: Labels::default(),
        spec,
    }
}

/// Whoever or whatever has the name now.
fn unique(roster: &Roster, kind: PolicyKind, name: &Name) -> anyhow::Result<UniqueName> {
    let found = roster.policy().unique(kind, name);
    found.with_context(|| format!("the fleet has no {kind} {name}"))
}

fn generate() -> SoftwareKey {
    SoftwareKey::generate(&mut rand::rng())
}

/// Lets a node run a relay, and tells the fleet about it.
pub(crate) async fn use_relay(client: &Client, url: &str, port: u16) -> anyhow::Result<()> {
    let fleet = (client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody)).await?;
    let node = NodeRef::Id(fleet.node);
    let known = client.call(
        &ops::NODE_SETTINGS_GET,
        NodePath { node: node.clone() },
        NoQuery {},
        NoBody,
    );
    let settings = NodeSettings {
        relay: Some(RelayServerSpec {
            bind: ([127, 0, 0, 1], port).into(),
            url: url.to_owned(),
            tls: RelayTls::None,
            limits: Default::default(),
        }),
        ..known.await?.spec
    };
    let query = PutQuery::default;
    let path = NodePath { node };
    (client.call(&ops::NODE_SETTINGS_PUT, path, query(), put(settings))).await?;
    let roster = client.roster().await?;
    let own = roster
        .node(&fleet.node)
        .context("the node is in no fleet")?;
    let relay = RelaySpec {
        url: url.to_owned(),
        host_hints: vec![[127, 0, 0, 1].into()],
        node: Some(own.name.clone()),
        disabled: false,
    };
    let path = NamePath {
        name: own.name.clone(),
    };
    client
        .call(&ops::RELAY_PUT, path, query(), put(relay))
        .await?;
    Ok(())
}

/// Somebody with a key of their own, who talks to the fleet over the network.
pub struct Member {
    context: Context,
    /// Has the file with the key.
    _home: TempDir,
}

impl Member {
    fn new(roster: &Roster, kind: KeyKind, user: &Name, key: &SoftwareKey) -> anyhow::Result<Self> {
        let home = TempDir::with_prefix("roost-test-")?;
        let file: PathBuf = home.path().join("key");
        save_key(&file, key)?;
        let mut context = Context {
            name: "test".parse()?,
            fleet: roster.fleet_id(),
            signer: KeyRef { kind, file },
            user: user.clone(),
            nodes: Vec::new(),
            relays: Vec::new(),
            authorities: Vec::new(),
            home: None,
            members: Vec::new(),
        };
        context.update(roster)?;
        Ok(Self {
            context,
            _home: home,
        })
    }

    /// A client of its own. With a node, it sends there whatever any node can answer.
    pub async fn client(&self, node: Option<NodeId>) -> anyhow::Result<Client> {
        let options = ConnectOptions {
            node,
            ..ConnectOptions::default()
        };
        Ok(Client::fleet(&self.context, options).await?)
    }

    pub fn context(&self) -> &Context {
        &self.context
    }
}

impl Instance {
    /// Makes the test the owner of this node's fleet, unless it is already.
    async fn authority(&self) -> anyhow::Result<&SoftwareKey> {
        let claimed = self.authority.get_or_try_init(async || {
            let client = self.client().await?;
            let fleet = client.call(&ops::FLEET_GET, NoPath {}, NoQuery {}, NoBody);
            ensure!(
                !fleet.await?.claimed,
                "somebody else owns the fleet, and only an owner can let others in"
            );
            let (authority, device) = (generate(), generate());
            let key = |name: &str, key: &SoftwareKey| {
                anyhow::Ok(NewKey {
                    name: name.parse()?,
                    public_key: key.public(),
                    assurance: Assurance::Software,
                })
            };
            let claim = ClaimFleet {
                user: OWNER.parse()?,
                authority: key("test", &authority)?,
                device: key("test", &device)?,
            };
            client
                .call(&ops::FLEET_CLAIM, NoPath {}, NoQuery {}, claim)
                .await?;
            anyhow::Ok(authority)
        });
        claimed.await
    }

    /// Creates a user, with a role everywhere if there is one.
    pub async fn add_user(&self, user: &str, role: Option<&str>) -> anyhow::Result<()> {
        let client = self.client().await?;
        let name: Name = user.parse()?;
        let path = || NamePath { name: name.clone() };
        let query = PutQuery::default;
        client
            .call(&ops::USER_PUT, path(), query(), put(UserSpec::default()))
            .await?;
        if let Some(role) = role {
            let entry = AclSpec {
                path: "/".parse()?,
                subject: Subject::User(name.clone()),
                role: role.parse()?,
                propagate: true,
            };
            client
                .call(&ops::ACL_PUT, path(), query(), put(entry))
                .await?;
        }
        Ok(())
    }

    fn approve(
        &self,
        roster: &Roster,
        authority: &SoftwareKey,
        grant: KeyGrant,
    ) -> anyhow::Result<Signed<KeyBinding>> {
        let binding = roster.approval(grant, Some(now().after(HOUR)));
        Ok(Signed::sign(&binding, authority)?)
    }

    /// Gives a user a device, which can do nothing that the role `ceiling` lacks.
    pub async fn add_device(
        &self,
        user: &str,
        device: &str,
        ceiling: Option<&str>,
    ) -> anyhow::Result<Member> {
        let authority = self.authority().await?;
        let client = self.client().await?;
        let roster = client.roster().await?;
        let key = generate();
        let (user, name): (Name, Name) = (user.parse()?, device.parse()?);
        let spec = DeviceSpec {
            user: user.clone(),
            public_key: key.public(),
            roles_ceiling: ceiling.map(str::parse).transpose()?,
            expires_at: None,
        };
        let grant = KeyGrant {
            name: name.clone(),
            key: spec.public_key,
            owner: KeyOwner::Device {
                user: unique(&roster, PolicyKind::User, &user)?,
            },
            assurance: Assurance::Software,
            roles_ceiling: (spec.roles_ceiling.as_ref())
                .map(|role| unique(&roster, PolicyKind::Role, role))
                .transpose()?,
            not_after: None,
        };
        let request = PutKey {
            labels: Labels::default(),
            spec,
            binding: Some(self.approve(&roster, authority, grant)?),
        };
        let path = NamePath { name };
        (client.call(&ops::DEVICE_PUT, path, PutQuery::default(), request)).await?;
        Member::new(&*client.roster().await?, KeyKind::Device, &user, &key)
    }

    /// Creates a token. `spec` says what it may do, for the key that this returns.
    pub async fn add_token(
        &self,
        name: &str,
        spec: impl FnOnce(roost_auth::PublicKey) -> TokenSpec,
    ) -> anyhow::Result<Member> {
        let authority = self.authority().await?;
        let client = self.client().await?;
        let roster = client.roster().await?;
        let key = generate();
        let name: Name = name.parse()?;
        let spec = spec(key.public());
        let user = spec.owner.clone();
        let grant = KeyGrant {
            name: name.clone(),
            key: spec.public_key,
            owner: KeyOwner::Token {
                user: unique(&roster, PolicyKind::User, &user)?,
            },
            assurance: Assurance::Software,
            roles_ceiling: None,
            not_after: spec.expires_at,
        };
        let request = PutKey {
            labels: Labels::default(),
            spec,
            binding: Some(self.approve(&roster, authority, grant)?),
        };
        let path = NamePath { name };
        (client.call(&ops::TOKEN_PUT, path, PutQuery::default(), request)).await?;
        Member::new(&*client.roster().await?, KeyKind::Token, &user, &key)
    }

    /// Announces an invite and returns the text that uses it up.
    async fn invite(&self, kind: InviteKind) -> anyhow::Result<String> {
        let authority = self.authority().await?;
        let client = self.client().await?;
        let roster = client.roster().await?;
        let once = generate();
        let grant = InviteGrant {
            fleet: roster.fleet_id(),
            id: InviteGrant::id_of(&once.public()),
            kind,
            key: once.public(),
            not_after: now().after(HOUR),
        };
        let grant = Signed::sign(&grant, authority)?;
        let request = CreateInvite {
            invite: grant.clone(),
        };
        client
            .call(&ops::INVITE_CREATE, NoPath {}, NoQuery {}, request)
            .await?;
        let home = roster.home();
        let home = roster.node(&home).context("the fleet has no home")?;
        let relays: Vec<_> = roster.relays().cloned().collect();
        let token = InviteToken {
            grant,
            secret: SecretBytes::new(once.to_secret().to_vec()),
            home: NodeAddr {
                node: home.id,
                transport_key: home.transport_key,
                direct: home.addrs.clone(),
                relays: relays.clone(),
            },
            relays,
        };
        Ok(token.to_text().to_string())
    }

    /// Moves another node into this node's fleet.
    pub async fn add_node(&self, other: &Instance) -> anyhow::Result<NodeId> {
        let invite = self.invite(InviteKind::Node {
            labels: Labels::default(),
            pools: BTreeSet::new(),
            explicit_only: false,
        });
        let request = JoinFleet {
            invite: invite.await?,
            name: None,
        };
        let client = other.client().await?;
        let fleet = client.call(&ops::FLEET_JOIN, NoPath {}, NoQuery {}, request);
        Ok(fleet.await?.node)
    }

    /// A user on another machine, invited with this role.
    pub async fn invite_client(&self, user: &str, role: &str) -> anyhow::Result<ClientEnv> {
        self.add_user(user, Some(role)).await?;
        let roster = self.client().await?.roster().await?;
        let invite = self.invite(InviteKind::Device {
            user: unique(&roster, PolicyKind::User, &user.parse()?)?,
            roles_ceiling: None,
        });
        let invite = invite.await?;
        let client = ClientEnv::new()?;
        let output = client.roost(&["login", &invite]).await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "roost login: {stderr}");
        // A system node on the test host can remain the default after login.
        let output = client.roost(&["context", "use", "home"]).await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "roost context use: {stderr}");
        Ok(client)
    }

    /// Adds a line to what the daemon reads at its next start.
    pub fn configure(&self, line: &str) -> anyhow::Result<()> {
        let file = self.state_dir().join("node.toml");
        let text = fs::read_to_string(&file)?;
        Ok(fs::write(file, format!("{line}\n{text}"))?)
    }
}
