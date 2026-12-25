//! What happened, what is happening, and who was allowed to do it.

use berth_api::{
    ListQuery, NoBody, NoPath, Operation, OperationPath, OperationQuery, ProblemCode, ops,
};
use berth_auth::{NodeRef, Principal, UserVia};
use berth_client::{Client, ClientError};
use berth_types::OperationId;

use crate::{
    app::App,
    output::{self, Row},
};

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
