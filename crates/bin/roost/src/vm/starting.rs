//! Whoever creates a VM and at once wants something of its guest waits until the guest is there. A VM
//! that was stopped because nobody used it comes back for that.

use std::time::Duration;

use roost_api::{
    LockInfo, NoBody, NodeRef, OpKind, Operation, OperationPath, OperationQuery, PowerQuery,
    ProblemCode, StopReason, Vm, VmPath, ops,
};
use roost_client::{ApiStream, Client, ClientError, patience};
use roost_spec::VmPhase;
use roost_types::VmRef;
use tokio::time::{Instant, sleep};

use super::{Which, graceful, typed};
use crate::{
    app::{App, goes_on, succeeded},
    output,
};

pub const PAUSE: Duration = Duration::from_secs(1);
/// Each try is one more entry in the audit log of the node, so they get rarer after this many.
const QUICK: u32 = 10;
const LATER: u32 = 5;

#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct Wait {
    /// Fail at once if the guest is still starting, or if its VM is down because nobody used it.
    #[arg(long)]
    pub no_wait: bool,
}

impl Wait {
    /// For how long, if at all.
    pub fn limit(self, app: &App) -> Option<Duration> {
        (!self.no_wait).then(|| app.patience(Duration::ZERO))
    }
}

/// The patience of whoever wants one thing.
pub struct Patience {
    until: Option<Instant>,
    tries: u32,
    /// Gone once it has brought the VM back, so that one that goes down again stays down.
    waker: Option<Waker>,
}

impl Patience {
    pub fn new(limit: Option<Duration>) -> Self {
        Self {
            until: limit.map(|limit| Instant::now() + limit),
            tries: 0,
            waker: None,
        }
    }

    /// `time`, or what is left if that is less.
    pub fn at_most(&self, time: Duration) -> Duration {
        let left = self.until.map(|until| until.duration_since(Instant::now()));
        left.map_or(time, |left| left.min(time))
    }

    /// Waits a moment before the next try, and says once for `what`. False if it is over.
    pub async fn lasts(&mut self, what: &str) -> bool {
        if self.until.is_none_or(|until| Instant::now() >= until) {
            return false;
        }
        if self.tries == 0 {
            output::note(format!("roost: waiting for {what}"));
        }
        self.tries += 1;
        sleep(if self.tries > QUICK {
            PAUSE * LATER
        } else {
            PAUSE
        })
        .await;
        true
    }

    pub async fn open<F>(&mut self, attempt: impl Fn() -> F) -> Result<ApiStream, ClientError>
    where
        F: Future<Output = Result<ApiStream, ClientError>>,
    {
        loop {
            match attempt().await {
                Err(error) if is_starting(&error) && self.lasts(AGENT).await => {}
                Err(error) => self.wake(error).await?,
                Ok(stream) => return Ok(stream),
            }
        }
    }

    /// Brings the VM back if it is down because nobody used it, after the node has refused a stream.
    /// Otherwise that was the answer.
    pub async fn wake(&mut self, error: ClientError) -> Result<(), ClientError> {
        let is_down =
            has_code(&error, ProblemCode::Conflict) || has_code(&error, ProblemCode::Locked);
        let Some(waker) = self.waker.take_if(|_| is_down) else {
            return Err(error);
        };
        // Whoever may use the guest may perhaps not look at its VM.
        let Ok(vm) = waker.look().await else {
            return Err(error);
        };
        if idle_stop(&vm).is_none() && !is_down_as_idle(&vm) {
            // Somebody else may have brought it back meanwhile.
            let is_back = vm.status.phase == VmPhase::Running;
            return if is_back { Ok(()) } else { Err(error) };
        }
        let Some(limit) = waker.limit else {
            return Err(match error {
                ClientError::Api(problem) => problem
                    .with_hint("nobody used the VM; without --no-wait, this starts it again")
                    .into(),
                error => error,
            });
        };
        waker.up(vm).await?;
        self.until = Some(Instant::now() + limit);
        Ok(())
    }
}

/// For whoever wants something of a guest whose VM may be down because nobody used it.
#[derive(Clone)]
pub struct Waker {
    client: Client,
    which: Which,
    /// What the person said, for operations.
    timeout: Option<Duration>,
    /// For the guest. Without one nobody waits, and nothing is started either.
    limit: Option<Duration>,
}

impl Waker {
    pub fn new(app: &App, client: &Client, which: &Which, wait: Wait) -> Self {
        Self {
            client: client.clone(),
            which: which.clone(),
            timeout: app.timeout(),
            limit: wait.limit(app),
        }
    }

    /// For one thing of the guest.
    pub fn patience(&self) -> Patience {
        Patience {
            waker: Some(self.clone()),
            ..Patience::new(self.limit)
        }
    }

    pub async fn look(&self) -> Result<Vm, ClientError> {
        self.which.get(&self.client).await
    }

    /// Starts the VM if nobody used it and it is down for that, or about to be. Returns it as it is
    /// then. A VM that is down for any other reason stays down.
    pub async fn up(&self, mut vm: Vm) -> Result<Vm, ClientError> {
        let Some(limit) = self.limit else {
            return Ok(vm);
        };
        let name = vm.metadata.name.clone();
        if let Some(lock) = idle_stop(&vm) {
            // The node starts nothing before the stop is over. It has to hear now that somebody
            // wants the VM, because it may delete one that nobody wants together with its stop.
            match self.ask(&vm).await {
                Err(error) if has_code(&error, ProblemCode::Locked) => {}
                asked => return self.follow(&vm, asked).await,
            }
            output::note(format!(
                "roost: {name} is shutting down, because nobody used it; it starts again after that"
            ));
            let path = OperationPath {
                operation: lock.operation,
            };
            let query = OperationQuery {
                node: Some(NodeRef::Id(vm.status.node.id)),
            };
            let stop = (self.client).call(&ops::OPERATION_GET, path, query, NoBody);
            // If it fails, the guest did not shut down, and the VM goes on.
            self.finished(&stop.await?, graceful(Some(&vm))).await?;
            vm = self.look().await?;
        }
        if is_started(&vm) && is_down_as_idle(&vm) {
            output::note(format!(
                "roost: {name} was stopped, because nobody used it; somebody is starting it already"
            ));
            // Whoever may not start it can still wait for that.
            let until = Instant::now() + limit;
            while is_started(&vm) && Instant::now() < until {
                sleep(PAUSE).await;
                vm = self.look().await?;
            }
        }
        if vm.status.phase != VmPhase::Stopped || !is_down_as_idle(&vm) {
            return Ok(vm);
        }
        self.follow(&vm, self.ask(&vm).await).await
    }

    async fn ask(&self, vm: &Vm) -> Result<Operation, ClientError> {
        let id = vm.metadata.id.parse();
        let path = VmPath {
            // The name can be that of another VM by now.
            vm: id.map_or_else(|_| self.which.vm.clone(), VmRef::Id),
        };
        let query = PowerQuery {
            project: self.which.project.clone(),
            ..PowerQuery::default()
        };
        (self.client)
            .call(&ops::VM_START, path, query, NoBody)
            .await
    }

    /// The VM once this start of it is over.
    async fn follow(
        &self,
        vm: &Vm,
        start: Result<Operation, ClientError>,
    ) -> Result<Vm, ClientError> {
        let done = async {
            let start = start?;
            let name = &vm.metadata.name;
            output::note(format!(
                "roost: {name} was stopped, because nobody used it; starting it"
            ));
            succeeded(self.finished(&start, Duration::ZERO).await?)
        };
        done.await.map_err(|error| explained(vm, error))?;
        self.look().await
    }

    async fn finished(
        &self,
        operation: &Operation,
        more: Duration,
    ) -> Result<Operation, ClientError> {
        let limit = patience(self.timeout, operation, more);
        let done = self.client.wait(operation, limit).await;
        done.inspect_err(|_| output::note(format!("roost: {}", goes_on(operation))))
    }
}

/// The operation that asks the guest to shut down because nobody uses the VM.
fn idle_stop(vm: &Vm) -> Option<&LockInfo> {
    let lock = vm.status.lock.as_ref();
    lock.filter(|lock| lock.reason == StopReason::Idle.key())
}

/// Whether somebody is starting it.
fn is_started(vm: &Vm) -> bool {
    let lock = vm.status.lock.as_ref();
    vm.status.phase == VmPhase::Starting
        || lock.is_some_and(|lock| lock.reason == OpKind::Start.key())
}

/// Also while somebody starts it.
fn is_down_as_idle(vm: &Vm) -> bool {
    let status = &vm.status;
    let last_stop = status.last_stop.as_ref();
    matches!(status.phase, VmPhase::Stopped | VmPhase::Starting)
        && last_stop.is_some_and(|stop| stop.reason == StopReason::Idle)
}

/// Whoever only wanted something of the guest did not ask for a start.
fn explained(vm: &Vm, error: ClientError) -> ClientError {
    let ClientError::Api(mut problem) = error else {
        return error;
    };
    let (name, typed) = (&vm.metadata.name, typed(vm));
    let hint = match problem.code {
        ProblemCode::Forbidden => Some(format!(
            "whoever has vm.power on {name} can start it with `roost vm start {typed}`"
        )),
        ProblemCode::NoCapacity => Some(format!(
            "others have its CPUs and memory by now: stop another VM on {}, or give this one less \
             with `roost vm set {typed} --memory`",
            vm.status.node.name
        )),
        _ => None,
    };
    problem.hint = problem.hint.take().or(hint);
    let is_down = match idle_stop(vm) {
        Some(_) => "is shutting down",
        None => "was stopped",
    };
    problem.detail = format!(
        "{name} {is_down}, because nobody used it, and cannot start again: {}",
        problem.detail
    );
    ClientError::Api(problem)
}

pub const AGENT: &str = "the guest agent, because the guest is still starting";

pub fn is_starting(error: &ClientError) -> bool {
    has_code(error, ProblemCode::GuestStarting)
}

pub fn has_code(error: &ClientError, code: ProblemCode) -> bool {
    error.problem().is_some_and(|problem| problem.code == code)
}
