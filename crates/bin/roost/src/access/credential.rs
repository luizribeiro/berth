//! API tokens and devices. Somebody has to approve each of their keys.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context as _;
use clap::ValueEnum;
use roost_api::{Device, ListQuery, NamePath, PutKey, Token};
use roost_auth::{
    DeviceSpec, PolicyKind, PublicKey, ScopePath, Signed, Signer as _, SoftwareKey, TokenRole,
    TokenSpec,
};
use roost_client::{Client, KeyKind};
use roost_fleet_core::{Assurance, KeyBinding, KeyGrant, KeyOwner, Roster};
use roost_types::Name;

use crate::{
    app::App,
    exit::{not_found, usage},
    keys::{self, AuthorityOption},
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
    parse,
};

const TOKENS: Kind<Token> = Kind::new("token");
const DEVICES: Kind<Device> = Kind::new("device");

#[derive(Debug, clap::Subcommand)]
pub enum TokenCommand {
    /// List them.
    List,
    /// Show one.
    Show { name: Name },
    /// Make a key for a program, and give it roles.
    Create {
        name: Name,
        /// The user that the token acts for. It can never do more than its owner. You, when absent.
        #[arg(long, value_name = "USER")]
        owner: Option<Name>,
        /// What the token may do, such as /projects/lab=operator.
        #[arg(long, value_name = "PATH=ROLE", value_parser = parse::pair::<ScopePath, Name>)]
        role: Vec<(ScopePath, Name)>,
        /// Where to write the new private key.
        #[arg(long, value_name = "FILE", required_unless_present = "public_key")]
        key_file: Option<PathBuf>,
        /// Save a context for this token, so `roost --context NAME` uses it.
        #[arg(long, value_name = "NAME", conflicts_with = "public_key")]
        save_context: Option<Name>,
        #[command(flatten)]
        key: NewKey,
        #[command(flatten)]
        write: Write,
    },
    /// Change the roles or the end of a token.
    Set {
        name: Name,
        /// All that the token may do from now on.
        #[arg(long, value_name = "PATH=ROLE", value_parser = parse::pair::<ScopePath, Name>)]
        role: Vec<(ScopePath, Name)>,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Revoke a token for good.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum DeviceCommand {
    /// List them.
    List,
    /// Show one.
    Show { name: Name },
    /// Add a device whose public key you know. `roost fleet invite device` is easier.
    Create {
        name: Name,
        /// Whose device it is. Yours, when absent.
        #[arg(long)]
        user: Option<Name>,
        /// The device can do nothing that this role lacks.
        #[arg(long, value_name = "ROLE")]
        ceiling: Option<Name>,
        #[command(flatten)]
        key: NewKey,
        #[command(flatten)]
        write: Write,
    },
    /// Change what a device may do.
    Set {
        name: Name,
        /// The device can do nothing that this role lacks.
        #[arg(long, value_name = "ROLE")]
        ceiling: Option<Name>,
        /// Undo --ceiling.
        #[arg(long, conflicts_with = "ceiling")]
        no_ceiling: bool,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Revoke a device for good.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::{Binding, under};
    let with_create = |[list, show, set, delete]: [Binding; 4]| {
        let create = set
            .clone()
            .named("create")
            .needs(&roost_api::ops::ROSTER_GET);
        [list, show, create, set, delete]
    };
    let tokens = under("token", with_create(TOKENS.bindings()));
    let devices = under("device", with_create(DEVICES.bindings()));
    [tokens, devices].concat()
}

/// What is said about a key when it is approved.
#[derive(Debug, clap::Args)]
pub struct NewKey {
    /// The public key, as Roost prints it.
    #[arg(long, value_name = "KEY")]
    public_key: Option<PublicKey>,
    /// How well the private key is protected.
    #[arg(long, value_enum, default_value_t = Protection::Software)]
    assurance: Protection,
    /// The key ends after this time, such as 90d.
    #[arg(long, value_parser = parse::duration)]
    expires: Option<Duration>,
    #[command(flatten)]
    authority: AuthorityOption,
    /// Print the signed approval for a Nix configuration, and change nothing in the fleet. The user
    /// has to exist: whoever has the same name later needs another approval.
    #[arg(long, conflicts_with = "dry_run")]
    print_binding: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Protection {
    /// A file, which whoever reads the disk can copy.
    Software,
    /// A chip that never lets go of it.
    Hardware,
}

impl From<Protection> for Assurance {
    fn from(protection: Protection) -> Self {
        match protection {
            Protection::Software => Self::Software,
            Protection::Hardware => Self::Hardware,
        }
    }
}

impl NewKey {
    fn approve(
        &self,
        app: &App,
        client: &Client,
        roster: &Roster,
        (name, key, owner): (Name, PublicKey, KeyOwner),
        ceiling: Option<&Name>,
    ) -> anyhow::Result<Signed<KeyBinding>> {
        let approver = self.authority.approver(&app.contexts, client, roster)?;
        let ceiling = ceiling.map(|role| keys::named(roster, PolicyKind::Role, role));
        let grant = KeyGrant {
            name,
            key,
            owner,
            assurance: self.assurance.into(),
            roles_ceiling: ceiling.transpose()?,
            not_after: self.expires.map(parse::later),
        };
        Ok(Signed::sign(&roster.approval(grant, None), &approver)?)
    }
}

/// Whoever this device belongs to.
fn myself(client: &Client) -> anyhow::Result<Name> {
    let context = client.context();
    let user = context.map(|context| context.user.clone());
    user.ok_or_else(|| usage("say which user the key is for"))
}

fn roles(roles: Vec<(ScopePath, Name)>) -> Vec<TokenRole> {
    let role = |(path, role)| TokenRole {
        path,
        role,
        propagate: true,
    };
    roles.into_iter().map(role).collect()
}

pub async fn token(app: &App, command: TokenCommand) -> anyhow::Result<()> {
    match command {
        TokenCommand::List => TOKENS.list(app, ListQuery::default()).await,
        TokenCommand::Show { name } => TOKENS.show(app, NamePath { name }, None).await,
        TokenCommand::Create {
            name,
            owner,
            role,
            key_file,
            save_context,
            key,
            write,
        } => {
            let client = app.client().await?;
            let path = NamePath { name: name.clone() };
            if !key.print_binding {
                TOKENS.must_be_new(&client, path.clone()).await?;
            }
            if let Some(context) = &save_context {
                keys::check_name(&app.contexts, context, "--save-context")?;
            }
            let roster = client.roster().await?;
            let owner = owner.map_or_else(|| myself(&client), Ok)?;
            let public = match (key.public_key, &key_file) {
                (Some(public), None) => public,
                (Some(_), Some(_)) => {
                    return Err(usage("either --public-key or --key-file, and not both"));
                }
                // Nothing is left behind, so this is another key than a real run makes.
                (None, Some(file)) if write.dry_run && !file.try_exists()? => {
                    SoftwareKey::generate(&mut rand::rng()).public()
                }
                (None, Some(file)) => keys::make_or_load(file)?.0.public(),
                (None, None) => return Err(usage("a token needs --key-file")),
            };
            let user = keys::named(&roster, PolicyKind::User, &owner)?;
            let named = (name, public, KeyOwner::Token { user });
            let binding = key.approve(app, &client, &roster, named, None)?;
            if key.print_binding {
                return output::json(&binding);
            }
            let body = PutKey {
                labels: write.labels.labels(),
                spec: TokenSpec {
                    owner: owner.clone(),
                    public_key: public,
                    roles: roles(role),
                    expires_at: expiry(&binding)?,
                },
                binding: Some(binding),
            };
            TOKENS.create(app, path, &write, body).await?;
            if let (Some(context), Some(file), false) = (save_context, key_file, write.dry_run) {
                save(app, &roster, context, owner, &file)?;
            }
            Ok(())
        }
        TokenCommand::Set {
            name,
            role,
            file,
            write,
        } => {
            let file: Option<TokenSpec> = file.read()?;
            let edit = |current: Option<TokenSpec>| {
                let missing = || not_found("there is no such token; make it with `create`");
                let current = current.ok_or_else(missing)?;
                let mut spec = file.unwrap_or(current);
                if !role.is_empty() {
                    spec.roles = roles(role);
                }
                Ok(spec)
            };
            (TOKENS.change(app, NamePath { name }, None, &write, edit)).await
        }
        TokenCommand::Delete { name, options } => {
            TOKENS.delete(app, NamePath { name }, None, &options).await
        }
    }
}

/// The spec must say the same as the approval.
fn expiry(binding: &Signed<KeyBinding>) -> anyhow::Result<Option<roost_types::UnixMillis>> {
    Ok(binding.peek_unverified()?.grant.not_after)
}

fn save(app: &App, roster: &Roster, name: Name, user: Name, file: &Path) -> anyhow::Result<()> {
    let file = std::path::absolute(file).context("the path of the key")?;
    let kind = KeyKind::Token;
    let mut context = keys::context(name, roster.fleet_id(), user, kind, file);
    context.update(roster)?;
    app.contexts.put(&context)?;
    app.contexts.refresh(&context.name, roster)?;
    output::note(format!("saved the context {}", context.name));
    Ok(())
}

pub async fn device(app: &App, command: DeviceCommand) -> anyhow::Result<()> {
    match command {
        DeviceCommand::List => DEVICES.list(app, ListQuery::default()).await,
        DeviceCommand::Show { name } => DEVICES.show(app, NamePath { name }, None).await,
        DeviceCommand::Create {
            name,
            user,
            ceiling,
            key,
            write,
        } => {
            let missing =
                || usage("a device needs --public-key; or use `roost fleet invite device`");
            let public = key.public_key.ok_or_else(missing)?;
            let client = app.client().await?;
            let path = NamePath { name: name.clone() };
            if !key.print_binding {
                DEVICES.must_be_new(&client, path.clone()).await?;
            }
            let roster = client.roster().await?;
            let user = user.map_or_else(|| myself(&client), Ok)?;
            let owner = KeyOwner::Device {
                user: keys::named(&roster, PolicyKind::User, &user)?,
            };
            let named = (name, public, owner);
            let binding = key.approve(app, &client, &roster, named, ceiling.as_ref())?;
            if key.print_binding {
                return output::json(&binding);
            }
            let body = PutKey {
                labels: write.labels.labels(),
                spec: DeviceSpec {
                    user,
                    public_key: public,
                    roles_ceiling: ceiling,
                    expires_at: expiry(&binding)?,
                },
                binding: Some(binding),
            };
            DEVICES.create(app, path, &write, body).await
        }
        DeviceCommand::Set {
            name,
            ceiling,
            no_ceiling,
            file,
            write,
        } => {
            let file: Option<DeviceSpec> = file.read()?;
            let edit = |current: Option<DeviceSpec>| {
                let missing = || {
                    not_found("there is no such device; invite it with `roost fleet invite device`")
                };
                let mut spec = file.unwrap_or(current.ok_or_else(missing)?);
                spec.roles_ceiling = match no_ceiling {
                    true => None,
                    false => ceiling.or(spec.roles_ceiling),
                };
                Ok(spec)
            };
            (DEVICES.change(app, NamePath { name }, None, &write, edit)).await
        }
        DeviceCommand::Delete { name, options } => {
            (DEVICES.delete(app, NamePath { name }, None, &options)).await
        }
    }
}

impl Row for Token {
    const HEADER: &'static [&'static str] = &["NAME", "OWNER", "ROLES", "EXPIRES", "REVOKED", "ID"];

    fn cells(&self) -> Vec<String> {
        let role = |role: &TokenRole| format!("{}={}", role.path, role.role);
        vec![
            self.metadata.name.to_string(),
            self.spec.owner.to_string(),
            output::joined(self.spec.roles.iter().map(role)),
            self.spec.expires_at.map(output::time).unwrap_or_default(),
            output::yes(self.status.revoked),
            self.status.id.to_string(),
        ]
    }
}

impl Row for Device {
    const HEADER: &'static [&'static str] =
        &["NAME", "USER", "CEILING", "EXPIRES", "REVOKED", "ID"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            self.spec.user.to_string(),
            output::maybe(self.spec.roles_ceiling.as_ref()),
            self.spec.expires_at.map(output::time).unwrap_or_default(),
            output::yes(self.status.revoked),
            self.status.id.to_string(),
        ]
    }
}
