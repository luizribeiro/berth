//! What every command needs: whom to talk to, and how to print.

use std::{
    io::ErrorKind,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, SystemTime},
};

use anyhow::Context as _;
use roost_api::{
    NoBody, NoPath, NoQuery, OpKind, OpState, Operation, Problem, ProblemCode, Version, ops,
};
use roost_client::{
    Choice, ChosenBy, Client, ClientError, ConnectOptions, ContextStore, Destination, PATIENCE,
    SYSTEM_SOCKET, Selection, SelectionInput, has_system_service, patience, select,
};
use roost_types::{Millis, Name, UnixMillis};
use serde::Serialize;

use crate::{
    Global,
    exit::{self, Exit, NoDaemon},
    local, offer,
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

pub struct App {
    pub global: Global,
    pub contexts: ContextStore,
    /// Whether this command may stop and ask to start a node.
    pub may_offer: bool,
    client: OnceLock<(Selection, Client)>,
}

impl App {
    pub fn new(global: Global, may_offer: bool) -> anyhow::Result<Self> {
        let config = directory("XDG_CONFIG_HOME", ".config")?;
        Ok(Self {
            global,
            contexts: ContextStore::new(config.join("roost")),
            may_offer,
            client: OnceLock::new(),
        })
    }

    pub fn format(&self) -> Format {
        self.global.output
    }

    pub fn is_json(&self) -> bool {
        self.global.output == Format::Json
    }

    /// How long to wait for something, if somebody said it.
    pub fn timeout(&self) -> Option<Duration> {
        self.global.timeout
    }

    /// How long to wait for something that needs at most `more` than other things do.
    pub fn patience(&self, more: Duration) -> Duration {
        (self.timeout()).unwrap_or_else(|| PATIENCE.saturating_add(more))
    }

    fn selection_input(&self) -> Result<SelectionInput, ClientError> {
        let input = SelectionInput::detect(
            self.global.context.clone(),
            self.global.instance.clone(),
            &self.contexts,
        )?;
        Ok(SelectionInput {
            is_typed: self.global.is_typed,
            ..input
        })
    }

    /// Where this command goes, and why.
    pub fn choice(&self) -> Result<Choice, ClientError> {
        select(&self.selection_input()?)
    }

    /// Where this command has gone, even if another command has selected something else since.
    pub fn selection(&self) -> Result<Selection, ClientError> {
        match self.client.get() {
            Some((selection, _)) => Ok(selection.clone()),
            None => Ok(self.choice()?.selection),
        }
    }

    /// The choice, or `None` if nobody made one and the default leads to nothing either.
    pub fn choice_in_use(&self) -> Result<Option<Choice>, ClientError> {
        Ok(Some(self.choice()?).filter(is_in_use))
    }

    /// Where commands would go with this context.
    pub fn selection_of(&self, context: Destination) -> Result<Selection, ClientError> {
        let input = SelectionInput {
            context: Some(context),
            ..self.selection_input()?
        };
        Ok(select(&input)?.selection)
    }

    /// Whether a node of this user would be the first place that this device knows. Only then does
    /// it become the selected one without anybody choosing it.
    pub fn is_first_destination(&self) -> Result<bool, ClientError> {
        Ok(self.contexts.current()?.is_none()
            && self.contexts.names()?.is_empty()
            && !has_system_service())
    }

    /// The node on this machine, whatever fleet is in use.
    pub async fn node_here(&self) -> Result<Client, ClientError> {
        let here = |context: Option<Destination>| {
            context.filter(|context| !matches!(context, Destination::Fleet(_)))
        };
        let input = self.selection_input()?;
        let input = SelectionInput {
            context: here(input.context),
            current_context: here(self.contexts.current()?),
            ..input
        };
        self.connect(&select(&input)?.selection).await
    }

    /// Whoever finds nobody at a place on this machine hears what helps.
    fn nobody_at(&self, choice: &Choice, error: ClientError) -> anyhow::Error {
        let why = if is_in_use(choice) {
            NoDaemon::at(&choice.selection)
        } else {
            // The default place means nothing to somebody who has no node there.
            Some(NoDaemon {
                said: "no connection is selected".to_owned(),
                hint: self.first_steps().to_owned(),
            })
        };
        why.map_or_else(|| error.into(), Into::into)
    }

    /// What helps somebody who has not chosen a place yet.
    pub fn first_steps(&self) -> &'static str {
        let knows_fleets = self.contexts.names().is_ok_and(|names| !names.is_empty());
        exit::first_steps(knows_fleets, local::roostd().is_some())
    }

    pub fn options(&self) -> ConnectOptions {
        ConnectOptions {
            relay_only: self.global.relay_only,
            ..ConnectOptions::default()
        }
    }

    async fn connect(&self, to: &Selection) -> Result<Client, ClientError> {
        Client::connect(to, &self.contexts, self.options()).await
    }

    pub async fn probe(&self, to: &Selection) -> Result<Option<Client>, ClientError> {
        match self.connect(to).await {
            Ok(client) => Ok(Some(client)),
            Err(error) if error.nobody_listens() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn client(&self) -> anyhow::Result<Client> {
        if let Some((_, client)) = self.client.get() {
            return Ok(client.clone());
        }
        let choice = self.choice()?;
        let (selection, client) = match self.connect(&choice.selection).await {
            Err(error) if error.nobody_listens() => offer::offer(self, &choice)
                .await?
                .ok_or_else(|| self.nobody_at(&choice, error))?,
            connected => (choice.selection, connected?),
        };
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
        let (_, client) = self.client.get_or_init(|| (selection, client));
        Ok(client.clone())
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
        let limit = patience(self.timeout(), operation, more);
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
            let running = |step: &&roost_api::Step| step.state == OpState::Running;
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
        let done = tokio::select! {
            done = done => Some(done),
            _ = tokio::signal::ctrl_c() => None,
        };
        drop(progress);
        let Some(done) = done else {
            output::note(format!("roost: {}", goes_on(operation)));
            return Err(Exit(INTERRUPTED).into());
        };
        Ok(succeeded(done.with_context(|| goes_on(operation))?)?)
    }

    /// Ends the connections. Also stores what changed in the fleet, so this device still finds it
    /// when the nodes that it knows are gone.
    pub async fn finish(&self) {
        let Some((_, client)) = self.client.get() else {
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

/// The node does not hear that nobody waits for the operation any more.
pub fn goes_on(operation: &Operation) -> String {
    let (id, node) = (&operation.id, &operation.node);
    format!("the operation goes on; follow it with `roost op wait {id} --node {node}`")
}

/// An operation that is over, or why it failed.
pub fn succeeded(done: Operation) -> Result<Operation, ClientError> {
    if done.state == OpState::Succeeded {
        return Ok(done);
    }
    let problem = done.error.unwrap_or_else(|| {
        let detail = format!("the operation {} failed without a reason", done.id);
        Problem::new(ProblemCode::Internal, detail)
    });
    Err(problem.into())
}

/// Whether somebody made this choice, or the default leads to a node.
fn is_in_use(choice: &Choice) -> bool {
    choice.by != ChosenBy::Default || has_default_node()
}

/// Whether a node is set up where commands go by default, whether or not it runs.
fn has_default_node() -> bool {
    if cfg!(target_os = "macos") {
        directory("XDG_STATE_HOME", ".local/state")
            .is_ok_and(|state| state.join("roost/default").exists())
    } else {
        has_system_service()
    }
}

/// Whether this user works with the node of the default place. A system service can be for others
/// only, and then its socket says so.
pub fn uses_default_node() -> bool {
    let is_refused = || {
        UnixStream::connect(SYSTEM_SOCKET)
            .is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
    };
    has_default_node() && (cfg!(target_os = "macos") || !is_refused())
}

/// What to say to somebody who waits longer than most guests need to shut down.
fn waits_for_guest(kind: OpKind, step: &roost_api::Step, now: UnixMillis) -> Option<String> {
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
        "waiting for the guest to shut down, {left} s left; `roost vm {verb} --force` cuts the power"
    ))
}

fn wall_clock() -> UnixMillis {
    UnixMillis::from_system_time(SystemTime::now())
}

fn describe(step: &roost_api::Step) -> String {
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
        let version = client.call(&ops::VERSION_GET, NoPath {}, NoQuery {}, NoBody);
        anyhow::Ok(version.await?)
    };
    let server = server.await;
    if let Err(error) = &server {
        output::warn(format!("no version of a node: {}", exit::said(error)));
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
