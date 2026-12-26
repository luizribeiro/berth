//! What a name stands for at the moment. Whoever gives a right to a group, on a pool or through a
//! role gives it to whatever is in there, and nobody can see that from the name.
//!
//! A node leaves out of a list what the caller may not see, and does not say so.

use std::collections::{BTreeMap, BTreeSet};

use berth_api::{ListQuery, NoBody, NoPath, ops};
use berth_auth::{AclSpec, RoleSpec, ScopePath, Subject};
use berth_client::{Client, ClientError};
use berth_types::Name;

use super::subject;
use crate::output;

type Members = BTreeMap<Name, BTreeSet<Name>>;

pub async fn of_entry(client: &Client, entry: &AclSpec) {
    if let Subject::Group(group) = &entry.subject {
        say(who_is_in(client, group).await, "who is in the group", group);
    }
    if let ScopePath::Pool(pool) = &entry.path {
        say(what_is_in(client, pool).await, "what is in the pool", pool);
    }
}

pub async fn of_role(client: &Client, role: &Name, before: &RoleSpec, after: &RoleSpec) {
    let new: Vec<_> = (after.privileges.difference(&before.privileges)).collect();
    if !new.is_empty() {
        let who = who_has(client, role).await.map(|who| {
            let new = output::joined(new);
            match who.is_empty() {
                true => format!(
                    "you see nobody who has the role {role} now; whoever has it or gets it gets {new}"
                ),
                false => format!(
                    "who has the role {role} now gets {new}, as far as you can see: {}",
                    who.join("; ")
                ),
            }
        });
        say(who, "who has the role", role);
    }
}

/// The change does not depend on it, and a name that does not exist is refused by the node.
fn say(found: Result<String, ClientError>, what: &str, name: &Name) {
    match found {
        Ok(text) => output::note(text),
        Err(error) => output::warn(format!("cannot tell {what} {name}: {error}")),
    }
}

async fn groups(client: &Client) -> Result<Members, ClientError> {
    let query = ListQuery::default();
    let groups = client.call(&ops::GROUP_LIST, NoPath {}, query, NoBody);
    let groups = groups.await?.items.into_iter();
    let members = groups.map(|group| (group.metadata.name, group.spec.members));
    Ok(members.collect())
}

async fn who_is_in(client: &Client, group: &Name) -> Result<String, ClientError> {
    let groups = groups(client).await?;
    Ok(match groups.get(group) {
        None => format!("you see no group {group}, so berth cannot tell who is in it"),
        Some(members) if members.is_empty() => {
            format!("nobody is in the group {group} now; the entry is for whoever joins it")
        }
        Some(members) => format!("in the group {group} now: {}", output::joined(members)),
    })
}

async fn what_is_in(client: &Client, pool: &Name) -> Result<String, ClientError> {
    let query = ListQuery::default();
    let nodes = client.call(&ops::NODE_LIST, NoPath {}, query, NoBody);
    let nodes = nodes.await?;
    let members = nodes.items.iter();
    let members = members.filter(|node| node.spec.pools.contains(pool));
    let members: Vec<_> = members.map(|node| &node.metadata.name).collect();
    let mut text = match members.is_empty() {
        true => {
            format!(
                "you see no node in the pool {pool} now; the entry is for all in it, now and later"
            )
        }
        false => format!(
            "in the pool {pool} now, as far as you can see: {}",
            output::joined(members)
        ),
    };
    if !nodes.unreachable.is_empty() {
        let silent = nodes.unreachable.iter().map(|node| &node.name);
        text += &format!("; no answer from {}", output::joined(silent));
    }
    Ok(text)
}

async fn who_has(client: &Client, role: &Name) -> Result<Vec<String>, ClientError> {
    let query = ListQuery::default;
    let entries = client.call(&ops::ACL_LIST, NoPath {}, query(), NoBody);
    let entries = entries.await?.items.into_iter();
    let entries: Vec<_> = (entries.map(|entry| entry.spec))
        .filter(|entry| entry.role == *role)
        .collect();
    let tokens = client.call(&ops::TOKEN_LIST, NoPath {}, query(), NoBody);
    let tokens = tokens.await?.items;
    let groups = groups(client).await?;
    let mut who = Vec::new();
    for AclSpec {
        path, subject: of, ..
    } in entries
    {
        let members = match &of {
            Subject::Group(group) => groups.get(group),
            _ => None,
        };
        let members = members.map(|members| match members.is_empty() {
            true => " (nobody now)".to_owned(),
            false => format!(" ({})", output::joined(members)),
        });
        let members = members.unwrap_or_default();
        who.push(format!("{}{members} at {path}", subject(&of)));
    }
    for token in tokens {
        let roles = token.spec.roles.iter().filter(|given| given.role == *role);
        who.extend(roles.map(|given| format!("token {} at {}", token.metadata.name, given.path)));
    }
    Ok(who)
}
