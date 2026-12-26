//! What every command needs: whom to talk to, and how to print.

use std::{
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use berth_api::{
    NoBody, NoPath, NoQuery, OpKind, OpState, Operation, Problem, ProblemCode, Version, ops,
};
use berth_client::{
    Client, ClientError, ConnectOptions, ContextStore, Selection, SelectionInput, select,
};
use berth_types::{Millis, Name, UnixMillis};
use serde::Serialize;

use crate::{
    Global,
    exit::{self, Exit, NoDaemon},
    output::{self, Format, Progress},
};

/// How old a saved context may get before the next command brings it up to date.
const CONTEXT_AGE: Duration = Duration::from_secs(60 * 60);
/// How long that may delay the end of a command.
const REFRESH_LIMIT: Duration = Duration::from_secs(5);
/// How long one node may delay it. Nodes are asked in two rounds, and both have to fit.
const NODE_LIMIT: Duration = Duration::from_secs(2);
/// What a shell says about a program that Ctrl-C ended.
const INTERRUPTED: u8 = 130;
/// Most guests are down by then. After that, whoever waits wants to know for how long.
const USUAL_SHUTDOWN: Millis = Millis(10_000);
/// How long to wait for something to finish when nobody says it.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

pub struct App {
    pub global: Global,
    pub contexts: ContextStore,
    client: OnceLock<Client>,
}

impl App {
    pub fn new(global: Global) -> anyhow::Result<Self> {
        let config = directory("XDG_CONFIG_HOME", ".config")?;
        Ok(Self {
            global,
            contexts: ContextStore::new(config.join("berth")),
            client: OnceLock::new(),
        })
    }

    pub fn format(&self) -> Format {
        self.global.output
    }

    pub fn is_json(&self) -> bool {
        self.global.output == Format::Json
    }

    /// How long to wait for something that needs at most `more` than other things do.
    pub fn patience(&self, more: Duration) -> Duration {
        patience(self.global.timeout, more)
    }

    fn selection_input(&self) -> Result<SelectionInput, ClientError> {
        let input = SelectionInput::detect(
            self.global.context.clone(),
            self.global.instance.clone(),
            &self.contexts,
        )?;
        Ok(SelectionInput {
            is_instance_typed: self.global.is_instance_typed,
            ..input
        })
    }

    pub fn selection(&self) -> Result<Selection, ClientError> {
        select(&self.selection_input()?)
    }

    /// The node on this machine, whatever context is in use.
    pub async fn node_here(&self) -> Result<Client, ClientError> {
        let input = SelectionInput {
            context: None,
            current_context: None,
            ..self.selection_input()?
        };
        Client::connect(&select(&input)?, &self.contexts, self.options()).await
    }

    /// Whoever talks to a node on this machine can start it, if that is what is missing.
    pub fn explain(&self, error: anyhow::Error) -> anyhow::Error {
        let nobody_listens = (error.downcast_ref()).is_some_and(ClientError::nobody_listens);
        match self.selection() {
            Ok(Selection::Socket(_)) if nobody_listens => NoDaemon(exit::said(&error)).into(),
            _ => error,
        }
    }

    pub fn options(&self) -> ConnectOptions {
        ConnectOptions {
            relay_only: self.global.relay_only,
            ..ConnectOptions::default()
        }
    }

    pub async fn client(&self) -> Result<Client, ClientError> {
        if let Some(client) = self.client.get() {
            return Ok(client.clone());
        }
        let client = Client::connect(&self.selection()?, &self.contexts, self.options()).await?;
        let client = match &self.global.via {
            // Not the code of an object that is missing, which a script would take for its own.
            Some(node) => (client.at(node).await).map_err(|error| match error.problem() {
                Some(problem) if problem.code == ProblemCode::NotFound => {
                    ClientError::Context(format!("--via: {problem}"))
                }
                _ => error,
            })?,
            None => client,
        };
        Ok(self.client.get_or_init(|| client).clone())
    }

    /// Waits until an operation has succeeded, and shows its steps meanwhile.
    pub async fn finish_operation(
        &self,
        client: &Client,
        operation: &Operation,
    ) -> anyhow::Result<Operation> {
        (self.finish_operation_within(client, operation, Duration::ZERO)).await
    }

    /// `more` is what it needs at most beyond what other things do.
    pub async fn finish_operation_within(
        &self,
        client: &Client,
        operation: &Operation,
        more: Duration,
    ) -> anyhow::Result<Operation> {
        // Somebody else may have begun it, and given the guest longer.
        let limit = self.patience(more.max(left_for_guest(operation, wall_clock())));
        let mut progress = Progress::new();
        let mut said = false;
        let mut warned = false;
        let done = client.wait_with(operation, limit, |operation| {
            let operation = match operation {
                Ok(operation) => operation,
                Err(error) => {
                    if !std::mem::replace(&mut warned, true) {
                        output::warn(format!("still waiting, but the node is silent: {error}"));
                    }
                    return;
                }
            };
            let running = |step: &&berth_api::Step| step.state == OpState::Running;
            let Some(step) = operation.steps.iter().find(running) else {
                return;
            };
            match waits_for_guest(operation.kind, step, wall_clock()) {
                // Whoever reads a pipe or a log needs to know it as well.
                Some(why) if !progress.show(&why) => {
                    if !std::mem::replace(&mut said, true) {
                        output::note(why);
                    }
                }
                Some(_) => {}
                None => {
                    progress.show(&describe(step));
                }
            }
        });
        // The node does not hear that nobody waits here.
        let goes_on = || {
            let (id, node) = (&operation.id, &operation.node);
            format!("the operation goes on; follow it with `berth op wait {id} --node {node}`")
        };
        let done = tokio::select! {
            done = done => Some(done),
            _ = tokio::signal::ctrl_c() => None,
        };
        drop(progress);
        let Some(done) = done else {
            output::note(format!("berth: {}", goes_on()));
            return Err(Exit(INTERRUPTED).into());
        };
        let done = done.with_context(goes_on)?;
        if done.state == OpState::Succeeded {
            return Ok(done);
        }
        let problem = done.error.unwrap_or_else(|| {
            let detail = format!("the operation {} failed without a reason", done.id);
            Problem::new(ProblemCode::Internal, detail)
        });
        Err(ClientError::from(problem).into())
    }

    /// Ends the connections. Also stores what changed in the fleet, so this device still finds it
    /// when the nodes that it knows are gone.
    pub async fn finish(&self) {
        let Some(client) = self.client.get() else {
            return;
        };
        if let Some(name) = client.context().map(|context| &context.name)
            && (self.contexts.age(name)).is_ok_and(|age| age > CONTEXT_AGE)
        {
            let refreshed = tokio::time::timeout(REFRESH_LIMIT, self.refresh(client, name));
            // The next command tries again, unless a node offered a roster that must not be used.
            if let Ok(Err(
                error @ (ClientError::Context(_)
                | ClientError::Reply(_)
                | ClientError::Disputed(..)),
            )) = refreshed.await
            {
                output::warn(format!("the context {name} is unchanged: {error}"));
            }
        }
        client.close().await;
    }

    /// Asks every node, because one that was stolen could keep its removal to itself.
    pub async fn refresh(&self, client: &Client, context: &Name) -> Result<(), ClientError> {
        let survey = client.within(NODE_LIMIT).survey().await?;
        self.contexts.refresh(context, survey.chain.roster())
    }
}

/// What to say to somebody who waits longer than most guests need to shut down.
fn waits_for_guest(kind: OpKind, step: &berth_api::Step, now: UnixMillis) -> Option<String> {
    // Afterwards the power goes, and nobody has to ask for that again.
    let gives_up_at = step.gives_up_at.filter(|until| now < *until)?;
    if now < step.started_at.after(USUAL_SHUTDOWN) {
        return None;
    }
    let left = gives_up_at.0.saturating_sub(now.0).div_ceil(1_000);
    // A deletion goes on once the VM is down, whoever saw to that.
    let verb = match kind {
        OpKind::Restart => OpKind::Restart,
        _ => OpKind::Stop,
    };
    Some(format!(
        "waiting for the guest to shut down, {left} s left; `berth vm {verb} --force` cuts the power"
    ))
}

fn left_for_guest(operation: &Operation, now: UnixMillis) -> Duration {
    let ends = operation.steps.iter().filter_map(|step| step.gives_up_at);
    let end = ends.max().unwrap_or(now);
    Duration::from_millis(end.0.saturating_sub(now.0))
}

fn wall_clock() -> UnixMillis {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let millis = now.unwrap_or_default().as_millis();
    UnixMillis(u64::try_from(millis).unwrap_or(u64::MAX))
}

fn describe(step: &berth_api::Step) -> String {
    let done = step.progress.map(|progress| match progress.total {
        Some(total) if total > 0 => {
            format!(" {}%", progress.done.saturating_mul(100) / total)
        }
        _ => format!(" {}", output::bytes(progress.done)),
    });
    format!("{}…{}", step.name, done.unwrap_or_default())
}

/// A directory of the user, by the XDG rules. A service has no HOME, but its user has a home.
pub fn directory(variable: &str, below_home: &str) -> anyhow::Result<PathBuf> {
    let absolute = |path: &PathBuf| path.is_absolute();
    let own = std::env::var_os(variable).map(PathBuf::from);
    let home = || std::env::home_dir().filter(absolute);
    (own.filter(absolute))
        .or_else(|| home().map(|home| home.join(below_home)))
        .with_context(|| format!("{variable} is not set, and this user has no home directory"))
}

/// Whoever says how long to wait means it, whatever is waited for.
fn patience(asked: Option<Duration>, more: Duration) -> Duration {
    asked.unwrap_or_else(|| PATIENCE.saturating_add(more))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Versions {
    client: &'static str,
    /// Absent when no node answers.
    server: Option<Version>,
}

pub async fn version(app: &App) -> anyhow::Result<()> {
    let server = async {
        let client = app.client().await?;
        (client.call(&ops::VERSION_GET, NoPath {}, NoQuery {}, NoBody)).await
    };
    let server = server.await;
    if let Err(error) = &server {
        output::warn(format!("no version of a node: {error}"));
    }
    let versions = Versions {
        client: env!("CARGO_PKG_VERSION"),
        server: server.ok(),
    };
    if app.is_json() {
        return output::json(&versions);
    }
    let mut lines = vec![("client", versions.client.to_owned())];
    if let Some(server) = versions.server {
        lines.push(("server", format!("{} (API {})", server.version, server.api)));
    }
    output::fields(&lines)
}

#[cfg(test)]
mod tests {
    use berth_types::{Blake3, NodeId, OperationId};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_guest_that_may_take_an_hour_to_shut_down_is_waited_for() {
        let [minute, hour] = [60, 60 * 60].map(Duration::from_secs);
        assert_eq!(patience(None, Duration::ZERO), 5 * minute);
        assert_eq!(patience(None, hour), 65 * minute);
        assert_eq!(patience(Some(minute), hour), minute);
    }

    #[test]
    fn a_guest_has_the_time_that_an_earlier_stop_gave_it() {
        let id = OperationId::new(UnixMillis(0), [0; 10]);
        let node = NodeId::from_digest(&Blake3::of(b"node"));
        let step = |ends: Option<u64>| json!({ "name": "stop", "state": "running", "startedAt": 0, "givesUpAt": ends });
        let left = |steps: [Value; 2]| {
            let operation = json!({
                "id": id, "node": node, "kind": "stop", "state": "running", "steps": steps,
                "createdAt": 0,
            });
            let operation = serde_json::from_value(operation).unwrap();
            left_for_guest(&operation, UnixMillis(5_000))
        };
        assert_eq!(
            left([step(None), step(Some(65_000))]),
            Duration::from_secs(60)
        );
        assert_eq!(left([step(Some(1_000)), step(None)]), Duration::ZERO);
    }
}
