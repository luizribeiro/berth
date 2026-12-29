//! Projects, users, groups, roles, ACL entries, API tokens and devices.

mod credential;
mod meaning;

use roost_api::{
    AclEntry, EffectiveQuery, Group, ListQuery, NamePath, NoBody, NoPath, NoQuery, Project,
    PutRequest, Resource, Role, User, ops,
};
use roost_auth::{
    AclSpec, GroupSpec, Privilege, ProjectSpec, RoleSpec, ScopePath, Subject, UserSpec,
};
use roost_client::Client;
use roost_types::Name;
use serde::{Serialize, de::DeserializeOwned};

pub use credential::Protection;

use crate::{
    app::App,
    exit::usage,
    history,
    object::{DeleteOptions, Kind, SpecFile, Write},
    output::{self, Row},
    parse,
    settings::DefaultOptions,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Projects, which hold VMs and volumes.
    #[command(subcommand)]
    Project(Objects<ProjectOptions>),
    /// People.
    #[command(subcommand)]
    User(Objects<UserOptions>),
    /// Sets of users.
    #[command(subcommand)]
    Group(Objects<GroupOptions>),
    /// Sets of privileges.
    #[command(subcommand)]
    Role(Objects<RoleOptions>),
    /// Who has which role where.
    #[command(subcommand)]
    Acl(Objects<AclOptions>),
    /// Keys for automation.
    #[command(subcommand)]
    Token(credential::TokenCommand),
    /// The devices that users log in from.
    #[command(subcommand)]
    Device(credential::DeviceCommand),
    /// Show what you, a user or a token may do.
    Effective {
        /// Where: /, /projects/NAME, /pools/NAME, /nodes/NAME, /vms/ID and so on.
        #[arg(default_value = "/")]
        path: ScopePath,
        #[arg(long, conflicts_with = "token")]
        user: Option<Name>,
        #[arg(long)]
        token: Option<Name>,
    },
}

/// The commands that every kind of object has.
#[derive(Debug, clap::Subcommand)]
pub enum Objects<O: clap::Args> {
    /// List them.
    List,
    /// Show one.
    Show { name: Name },
    /// Create one, or change what the options say about it.
    Set {
        name: Name,
        #[command(flatten)]
        options: O,
        #[command(flatten)]
        file: SpecFile,
        #[command(flatten)]
        write: Write,
    },
    /// Delete one.
    Delete {
        name: Name,
        #[command(flatten)]
        options: DeleteOptions,
    },
}

#[cfg(test)]
pub fn bindings() -> Vec<crate::bindings::Binding> {
    use crate::bindings::{bind, under};
    let [list, show, set, delete] = ROLES.bindings();
    let set = (set.needs(&ops::ACL_LIST).needs(&ops::TOKEN_LIST)).needs(&ops::GROUP_LIST);
    let roles = [list, show, set, delete];
    let [list, show, set, delete] = ACL.bindings();
    let acl = [
        list,
        show,
        set.needs(&ops::GROUP_LIST).needs(&ops::NODE_LIST),
        delete,
    ];
    [
        under("project", PROJECTS.bindings()),
        under("user", USERS.bindings()),
        under("group", GROUPS.bindings()),
        under("role", roles),
        under("acl", acl),
        credential::bindings(),
        vec![bind("effective", &ops::ACCESS_EFFECTIVE)],
    ]
    .concat()
}

/// Options that say something about an object.
trait Change<S> {
    fn change(self, current: Option<S>) -> anyhow::Result<S>;

    /// Shows what the change means at the moment, before it is made.
    async fn explain(_: &Client, _: &Name, _: Option<&S>, _: &S) {}
}

const PROJECTS: Kind<Project> = Kind::new("project");
const USERS: Kind<User> = Kind::new("user");
const GROUPS: Kind<Group> = Kind::new("group");
const ROLES: Kind<Role> = Kind::new("role");
const ACL: Kind<AclEntry> = Kind::new("ACL entry");

pub async fn run(app: &App, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Project(command) => objects(app, &PROJECTS, command).await,
        Command::User(command) => objects(app, &USERS, command).await,
        Command::Group(command) => objects(app, &GROUPS, command).await,
        Command::Role(command) => objects(app, &ROLES, command).await,
        Command::Acl(command) => objects(app, &ACL, command).await,
        Command::Token(command) => credential::token(app, command).await,
        Command::Device(command) => credential::device(app, command).await,
        Command::Effective { path, user, token } => {
            let query = EffectiveQuery {
                path: Some(path),
                user,
                token,
            };
            let client = app.client().await?;
            let access = client.call(&ops::ACCESS_EFFECTIVE, NoPath {}, query, NoBody);
            let access = access.await?;
            if app.is_json() {
                return output::json(&access);
            }
            if access.privileges.is_empty() {
                return output::line(format!("nothing at {}", access.path));
            }
            for privilege in &access.privileges {
                output::line(privilege)?;
            }
            Ok(())
        }
    }
}

async fn objects<S, T, O>(
    app: &App,
    kind: &Kind<Resource<S, T>>,
    command: Objects<O>,
) -> anyhow::Result<()>
where
    O: clap::Args + Change<S>,
    S: Serialize + DeserializeOwned + Clone,
    T: Serialize,
    Resource<S, T>: roost_api::Collection<Spec = S, Path = NamePath, Query = NoQuery, Body = PutRequest<S>>
        + Row
        + roost_api::Payload
        + DeserializeOwned,
    roost_api::List<Resource<S, T>>: roost_api::Payload + DeserializeOwned,
    roost_api::Applied<Resource<S, T>>: roost_api::Payload + DeserializeOwned,
    PutRequest<S>: roost_api::Payload,
{
    match command {
        Objects::List => kind.list(app, ListQuery::default()).await,
        Objects::Show { name } => kind.show(app, NamePath { name }, None).await,
        Objects::Set {
            name,
            options,
            file,
            write,
        } => {
            let file = file.read()?;
            let edit = |current: Option<S>| options.change(file.or(current));
            let explain = async |client: &Client, before: Option<&S>, after: &S| {
                O::explain(client, &name, before, after).await;
            };
            let path = NamePath { name: name.clone() };
            (kind.change_and_explain(app, path, None, &write, edit, explain)).await
        }
        Objects::Delete { name, options } => {
            kind.delete(app, NamePath { name }, None, &options).await
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct ProjectOptions {
    #[arg(long)]
    description: Option<String>,
    #[command(flatten)]
    defaults: DefaultOptions,
}

impl Change<ProjectSpec> for ProjectOptions {
    fn change(self, current: Option<ProjectSpec>) -> anyhow::Result<ProjectSpec> {
        let mut spec = current.unwrap_or_default();
        spec.description = self.description.unwrap_or(spec.description);
        self.defaults.change(&mut spec.defaults);
        Ok(spec)
    }
}

impl Row for Project {
    const HEADER: &'static [&'static str] = &["NAME", "DESCRIPTION"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            self.spec.description.clone(),
        ]
    }
}

#[derive(Debug, clap::Args)]
pub struct UserOptions {
    #[arg(long, value_name = "TEXT")]
    display_name: Option<String>,
    /// Refuse everything that the user's devices and tokens ask for.
    #[arg(long, conflicts_with = "enable")]
    disable: bool,
    /// Undo --disable.
    #[arg(long)]
    enable: bool,
    /// Treat this Unix user of a node as this user, without a key.
    #[arg(long, value_name = "NODE=UID", value_parser = parse::pair::<Name, u32>)]
    local_uid: Vec<(Name, u32)>,
    /// Undo --local-uid for a node.
    #[arg(long, value_name = "NODE")]
    no_local_uid: Vec<Name>,
}

impl Change<UserSpec> for UserOptions {
    fn change(self, current: Option<UserSpec>) -> anyhow::Result<UserSpec> {
        let mut spec = current.unwrap_or_default();
        spec.display_name = self.display_name.unwrap_or(spec.display_name);
        spec.disabled = (spec.disabled || self.disable) && !self.enable;
        spec.local_uids.extend(self.local_uid);
        spec.local_uids
            .retain(|node, _| !self.no_local_uid.contains(node));
        Ok(spec)
    }
}

impl Row for User {
    const HEADER: &'static [&'static str] = &["NAME", "DISPLAY NAME", "DISABLED", "UNIX USERS"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            self.spec.display_name.clone(),
            output::yes(self.spec.disabled),
            output::pairs(&self.spec.local_uids),
        ]
    }
}

#[derive(Debug, clap::Args)]
pub struct GroupOptions {
    /// Add a user.
    #[arg(long, value_name = "USER")]
    add: Vec<Name>,
    /// Remove a user.
    #[arg(long, value_name = "USER")]
    remove: Vec<Name>,
}

impl Change<GroupSpec> for GroupOptions {
    fn change(self, current: Option<GroupSpec>) -> anyhow::Result<GroupSpec> {
        let mut spec = current.unwrap_or_default();
        spec.members.extend(self.add);
        spec.members.retain(|user| !self.remove.contains(user));
        Ok(spec)
    }
}

impl Row for Group {
    const HEADER: &'static [&'static str] = &["NAME", "MEMBERS"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            output::joined(&self.spec.members),
        ]
    }
}

#[derive(Debug, clap::Args)]
pub struct RoleOptions {
    #[arg(long)]
    description: Option<String>,
    /// Add a privilege, such as vm.read.
    #[arg(long, value_name = "PRIVILEGE")]
    allow: Vec<Privilege>,
    /// Remove a privilege.
    #[arg(long, value_name = "PRIVILEGE")]
    remove: Vec<Privilege>,
}

impl Change<RoleSpec> for RoleOptions {
    fn change(self, current: Option<RoleSpec>) -> anyhow::Result<RoleSpec> {
        let mut spec = current.unwrap_or_default();
        spec.description = self.description.unwrap_or(spec.description);
        spec.privileges.extend(self.allow);
        (spec.privileges).retain(|privilege| !self.remove.contains(privilege));
        Ok(spec)
    }

    async fn explain(client: &Client, name: &Name, before: Option<&RoleSpec>, after: &RoleSpec) {
        // Nobody can have a role that does not exist.
        if let Some(before) = before {
            meaning::of_role(client, name, before, after).await;
        }
    }
}

impl Row for Role {
    const HEADER: &'static [&'static str] = &["NAME", "BUILT IN", "PRIVILEGES", "DESCRIPTION"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            output::yes(self.status.builtin),
            self.spec.privileges.len().to_string(),
            self.spec.description.clone(),
        ]
    }
}

#[derive(Debug, clap::Args)]
pub struct AclOptions {
    /// Where: /, /projects/NAME, /pools/NAME, /nodes/NAME, /vms/ID and so on.
    #[arg(long)]
    path: Option<ScopePath>,
    #[arg(long, group = "subject")]
    user: Option<Name>,
    #[arg(long, group = "subject")]
    group: Option<Name>,
    #[arg(long, group = "subject")]
    token: Option<Name>,
    /// A program on one node.
    #[arg(long, group = "subject", value_name = "NAME@NODE", value_parser = service)]
    service: Option<Subject>,
    #[arg(long)]
    role: Option<Name>,
    /// Whether the entry also covers everything below the path.
    #[arg(long, value_name = "true|false")]
    propagate: Option<bool>,
}

fn service(text: &str) -> Result<Subject, String> {
    let error = |error: roost_types::ParseError| error.to_string();
    let (name, node) = text.split_once('@').ok_or("expected NAME@NODE")?;
    Ok(Subject::Service {
        name: name.parse().map_err(error)?,
        node: node.parse().map_err(error)?,
    })
}

impl Change<AclSpec> for AclOptions {
    fn change(self, current: Option<AclSpec>) -> anyhow::Result<AclSpec> {
        let subject = (self.user.map(Subject::User))
            .or(self.group.map(Subject::Group))
            .or(self.token.map(Subject::Token))
            .or(self.service);
        let mut spec = match (current, self.path.clone(), subject.clone(), &self.role) {
            (Some(spec), ..) => spec,
            (None, Some(path), Some(subject), Some(role)) => AclSpec {
                path,
                subject,
                role: role.clone(),
                propagate: true,
            },
            _ => {
                return Err(usage(
                    "a new entry needs --path, --role, and one of --user, --group, --token and \
                     --service",
                ));
            }
        };
        spec.path = self.path.unwrap_or(spec.path);
        spec.subject = subject.unwrap_or(spec.subject);
        spec.role = self.role.unwrap_or(spec.role);
        spec.propagate = self.propagate.unwrap_or(spec.propagate);
        Ok(spec)
    }

    async fn explain(client: &Client, _: &Name, before: Option<&AclSpec>, after: &AclSpec) {
        if before != Some(after) {
            meaning::of_entry(client, after).await;
        }
    }
}

fn subject(subject: &Subject) -> String {
    match subject {
        Subject::User(name) => format!("user {name}"),
        Subject::Group(name) => format!("group {name}"),
        Subject::Token(name) => format!("token {name}"),
        Subject::Service { name, node } => format!("service {name}@{node}"),
    }
}

impl Row for AclEntry {
    const HEADER: &'static [&'static str] = &["NAME", "WHERE", "WHO", "ROLE", "AND BELOW"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.metadata.name.to_string(),
            self.spec.path.to_string(),
            subject(&self.spec.subject),
            self.spec.role.to_string(),
            output::yes(self.spec.propagate),
        ]
    }
}

pub async fn whoami(app: &App) -> anyhow::Result<()> {
    let client = app.client().await?;
    let who = client.call(&ops::WHOAMI_GET, NoPath {}, NoQuery {}, NoBody);
    let who = who.await?;
    if app.is_json() {
        return output::json(&who);
    }
    let mut lines = vec![
        ("who", history::principal(&who.principal)),
        ("node", who.node.to_string()),
    ];
    if let Some(context) = client.context() {
        lines.push(("context", context.name.to_string()));
        lines.push(("fleet", context.fleet.to_string()));
    }
    output::fields(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        text.parse().unwrap()
    }

    #[test]
    fn a_group_keeps_whoever_is_not_mentioned() {
        let current = GroupSpec {
            members: [name("ana"), name("eva")].into(),
        };
        let options = GroupOptions {
            add: vec![name("ida")],
            remove: vec![name("ana")],
        };
        let changed = options.change(Some(current)).unwrap();
        assert_eq!(output::joined(&changed.members), "eva, ida");
    }

    #[test]
    fn a_new_acl_entry_needs_everything_and_a_change_does_not() {
        let options = |path: Option<&str>, role: Option<&str>| AclOptions {
            path: path.map(|path| path.parse().unwrap()),
            user: path.map(|_| name("ana")),
            group: None,
            token: None,
            service: None,
            role: role.map(name),
            propagate: None,
        };
        let new = options(Some("/projects/lab"), Some("viewer"));
        let entry = new.change(None).unwrap();
        assert!(entry.propagate);
        let changed = options(None, Some("operator")).change(Some(entry.clone()));
        let expected = AclSpec {
            role: name("operator"),
            ..entry
        };
        assert_eq!(changed.unwrap(), expected);
        assert!(options(None, Some("viewer")).change(None).is_err());
    }

    #[test]
    fn a_service_is_named_with_its_node() {
        let expected = Subject::Service {
            name: name("ci"),
            node: name("attic"),
        };
        assert_eq!(service("ci@attic"), Ok(expected.clone()));
        assert_eq!(subject(&expected), "service ci@attic");
        assert!(service("ci").is_err());
    }
}
