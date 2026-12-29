//! What happened, what is happening, and who was allowed to do it.

use roost_api::{
    AuditQuery, AuditRecord, Event, EventQuery, ListQuery, NoBody, NoPath, Operation,
    OperationPath, OperationQuery, ProblemCode, Verdict, ops,
};
use roost_auth::{NodeRef, Principal, UserVia};
use roost_client::{Client, ClientError};
use roost_types::{Name, OperationId, UnixMillis};

use crate::{
    app::App,
    output::{self, Row},
    parse,
};

#[derive(Debug, clap::Args)]
pub struct Audit {
    /// Only what happened after this time, such as 1h for the last hour.
    #[arg(long, value_parser = parse::past)]
    since: Option<UnixMillis>,
    /// Show this many decisions, and a few more if those of the last moment belong together.
    #[arg(long)]
    limit: Option<u32>,
    /// Only what was denied.
    #[arg(long)]
    denied: bool,
    /// Ask only the node that answers, and not the others.
    #[arg(long)]
    local: bool,
}

#[derive(Debug, clap::Args)]
pub struct Events {
    /// Only events in this project.
    #[arg(long)]
    project: Option<Name>,
    /// Start after the event with this number.
    #[arg(long, value_name = "NUMBER")]
    since: Option<u64>,
}

#[derive(Debug, clap::Subcommand)]
pub enum Operations {
    /// List recent operations.
    List,
    /// Show one operation with its steps.
    Show(Which),
    /// Wait until an operation has finished. Fails if the operation failed.
    Wait(Which),
}

#[derive(Debug, clap::Args)]
pub struct Which {
    operation: OperationId,
    /// The node that runs it, if you know.
    #[arg(long)]
    node: Option<NodeRef>,
}

#[cfg(test)]
pub fn bindings() -> [crate::bindings::Binding; 5] {
    use crate::bindings::bind;
    [
        bind("audit", &ops::AUDIT_LIST),
        bind("events", &ops::EVENT_WATCH),
        bind("op.list", &ops::OPERATION_LIST),
        bind("op.show", &ops::OPERATION_GET).needs(&ops::OPERATION_LIST),
        bind("op.wait", &ops::OPERATION_GET).needs(&ops::OPERATION_LIST),
    ]
}

pub fn principal(principal: &Principal) -> String {
    match principal {
        Principal::User { user, via } => match via {
            UserVia::Device(device) => format!("user {user} with device {device}"),
            UserVia::LocalSocket { node, uid } => format!("user {user} as uid {uid} of {node}"),
        },
        Principal::Token { name, owner, .. } => format!("token {name} of user {owner}"),
        Principal::Service { name, node } => format!("service {name} of {node}"),
        Principal::LocalAdmin {
            node,
            uid,
            manifest,
        } => match manifest {
            Some(manifest) => format!("manifest {manifest} on {node}"),
            None => format!("administrator with uid {uid} of {node}"),
        },
        Principal::Workload(workload) => format!("VM {} on {}", workload.vm, workload.node),
        Principal::Node { node } => format!("node {node}"),
    }
}

fn verdict(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Allow { .. } => "allowed".into(),
        Verdict::Deny { .. } => "denied".into(),
        Verdict::Unauthenticated { .. } => "unauthenticated".into(),
        Verdict::Refused { .. } => "refused".into(),
        Verdict::Unknown => "unknown".into(),
    }
}

/// The reason in the words of the API, which every release can show.
fn reason(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Allow { reason } => word(reason),
        Verdict::Deny { code } => word(code),
        Verdict::Unauthenticated { reason } | Verdict::Refused { reason } => reason.clone(),
        Verdict::Unknown => String::new(),
    }
}

fn word(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => word,
        Ok(value) => value.to_string(),
        Err(_) => String::new(),
    }
}

impl Row for AuditRecord {
    const HEADER: &'static [&'static str] = &[
        "TIME",
        "VERDICT",
        "OPERATION",
        "TARGET",
        "WHO",
        "WHY",
        "TIMES",
    ];

    fn cells(&self) -> Vec<String> {
        vec![
            output::time(self.at),
            verdict(&self.verdict),
            self.op.clone(),
            self.target.clone(),
            self.principal
                .as_ref()
                .map_or_else(|| "nobody known".into(), principal),
            reason(&self.verdict),
            self.count.to_string(),
        ]
    }
}

pub async fn audit(app: &App, options: Audit) -> anyhow::Result<()> {
    let query = AuditQuery {
        since: options.since,
        limit: options.limit,
        denied: options.denied,
        local: options.local,
    };
    let client = app.client().await?;
    let list = (client.call(&ops::AUDIT_LIST, NoPath {}, query, NoBody)).await?;
    output::list(&list, app.format())
}

pub async fn events(app: &App, options: Events) -> anyhow::Result<()> {
    let query = EventQuery {
        project: options.project,
        since: options.since,
    };
    let client = app.client().await?;
    let mut last = options.since;
    let mut events = client.watch(&ops::EVENT_WATCH, NoPath {}, query).await?;
    while let Some(event) = events.next().await? {
        last = Some(event.seq);
        if app.is_json() {
            output::json_line(&event)?;
        } else {
            output::line(describe(&event))?;
        }
    }
    let more = last.map(|last| format!("; `--since {last}` goes on from here"));
    output::note(format!(
        "the node has ended the list{}",
        more.unwrap_or_default()
    ));
    Ok(())
}

fn describe(event: &Event) -> String {
    let name = event.name.as_ref().map_or(event.id.as_str(), Name::as_str);
    let time = output::time(event.at);
    let line = format!("{time}  {} {name} {}", event.kind, event.action);
    match event.message.as_str() {
        "" => line,
        message => format!("{line}: {message}"),
    }
}

impl Row for Operation {
    const HEADER: &'static [&'static str] = &["ID", "KIND", "STATE", "VM", "STARTED", "NODE"];

    fn cells(&self) -> Vec<String> {
        vec![
            self.id.to_string(),
            self.kind.to_string(),
            self.state.to_string(),
            output::maybe(self.vm.as_ref()),
            output::time(self.created_at),
            self.node.to_string(),
        ]
    }
}

pub async fn operations(app: &App, command: Operations) -> anyhow::Result<()> {
    let client = app.client().await?;
    match command {
        Operations::List => {
            let query = ListQuery::default();
            let list = client.call(&ops::OPERATION_LIST, NoPath {}, query, NoBody);
            output::list(&list.await?, app.format())
        }
        Operations::Show(which) => print_operation(app, &find(&client, &which).await?),
        Operations::Wait(which) => {
            let operation = find(&client, &which).await?;
            print_operation(app, &app.finish_operation(&client, &operation).await?)
        }
    }
}

/// Only the node that runs an operation knows it, and the id does not say which node that is.
async fn find(client: &Client, which: &Which) -> anyhow::Result<Operation> {
    let path = OperationPath {
        operation: which.operation,
    };
    let query = OperationQuery {
        node: which.node.clone(),
    };
    let asked = client.call(&ops::OPERATION_GET, path, query, NoBody).await;
    let missing = match asked {
        Err(ClientError::Api(problem))
            if problem.code == ProblemCode::NotFound && which.node.is_none() =>
        {
            problem
        }
        asked => return Ok(asked?),
    };
    let query = ListQuery::default();
    let list = client.call(&ops::OPERATION_LIST, NoPath {}, query, NoBody);
    let list = list.await?;
    output::unreachable(&list.unreachable);
    let found = (list.items.into_iter()).find(|operation| operation.id == which.operation);
    Ok(found.ok_or(ClientError::Api(missing))?)
}

pub fn print_operation(app: &App, operation: &Operation) -> anyhow::Result<()> {
    if app.is_json() {
        return output::json(operation);
    }
    let mut lines = vec![
        ("id", operation.id.to_string()),
        ("kind", operation.kind.to_string()),
        ("state", operation.state.to_string()),
        ("node", operation.node.to_string()),
        ("started", output::time(operation.created_at)),
    ];
    lines.extend(operation.vm.iter().map(|vm| ("vm", vm.to_string())));
    let finished = operation.finished_at.map(output::time);
    lines.extend(finished.map(|time| ("finished", time)));
    let error = operation.error.as_ref();
    lines.extend(error.map(|problem| ("error", problem.to_string())));
    for step in &operation.steps {
        lines.push(("step", format!("{} {}", step.name, step.state)));
    }
    output::fields(&lines)
}

#[cfg(test)]
mod tests {
    use roost_auth::{AllowReason, DenyCode};

    use super::*;

    #[test]
    fn a_decision_gives_its_reason() {
        let allow = Verdict::Allow {
            reason: AllowReason::Acl {
                entry: "ops".parse().unwrap(),
            },
        };
        assert_eq!(verdict(&allow), "allowed");
        assert_eq!(reason(&allow), r#"{"acl":{"entry":"ops"}}"#);
        let deny = Verdict::Deny {
            code: DenyCode::NoRole,
        };
        assert_eq!(
            (verdict(&deny), reason(&deny)),
            ("denied".into(), "noRole".into())
        );
    }
}
