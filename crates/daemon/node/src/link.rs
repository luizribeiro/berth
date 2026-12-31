//! The connection to the proxy of each VM that runs. It belongs to one run of the VM.

mod pause;

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use roost_api::{AgentState, AgentStatus, Condition, GuestKeys, Problem, StopReason};
use roost_caps::Cap;
use roost_host::ctl::{CtlClient, CtlError, CtlEvent, CtlEvents};
use roost_node_core::{Guest, GuestState, Ports, Report, Run};
use roost_privd_proto::{ExitRecord, StopStep, UnitState};
use roost_service::GuestRefusals;
use roost_spec::FieldError;
use roost_store::{Expect, Versioned};
use roost_types::{
    DeviceSlot, Generation, GiB, GuestMetadata, Incarnation, Millis, Name, NicReport, UnixMillis,
    VmId, VmUse,
};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, AgentRefusal, BackendError, ClientRole, EndpointHello,
    ErrorKind, ExitInfo, GuestBudget, GuestPolicy, Hint, PauseReason, PortEvent, RunState,
    StopCause, StopMode, VmmCommand, VmmEvent,
};
use tokio::{
    sync::{Mutex, Notify, watch},
    task::JoinSet,
    time::sleep,
};

use crate::{
    Node, State,
    definition::metadata,
    records::{Definition, VmRow, grown},
};

/// For a proxy to answer at all. One that runs does so at once.
const PATIENCE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(5);
/// For a proxy whose VM ended to end as well.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// The VM is up, so its proxy should be as well. A shorter time is a start or a restart.
const SILENCE: Millis = Millis(10_000);
/// For a VMM or an agent to do as it is told.
pub const ANSWER: Millis = Millis(10_000);
const MAX_HINTS: usize = 32;
/// How often a guest whose disk found no space on the host tries again.
const SPACE_AGAIN: Millis = Millis(30_000);
const FOREIGN: &str = "the VM was started by another version of roost, which this one cannot talk \
                       to; the VM itself may run well. Shut it down from inside, or use `roost vm \
                       stop --force` if a power cut is acceptable, and start it again";

pub struct Link {
    run: Incarnation,
    launch: Generation,
    since: UnixMillis,
    /// `None` until the proxy has said hello.
    client: watch::Receiver<Option<CtlClient>>,
    /// The proxy has said hello. The client follows once the proxy knows what the guest may do, and
    /// the VM may have ended by then.
    greeted: bool,
    /// The proxy was there and is gone.
    lost: bool,
    /// The VM was started by a version of roost whose proxy this one cannot talk to.
    is_foreign: bool,
    may_ask: bool,
    agent: AgentStatus,
    /// The network cards that the agent told of last.
    nics: Vec<NicReport>,
    /// What the agent told last about the use of the guest.
    report: Option<Report>,
    /// Since when the node hears if somebody uses a port of the guest.
    ports_since: Option<Millis>,
    /// Nothing can reach the agent any more, however well it is.
    lost_vsock: bool,
    run_state: RunState,
    waiting_for_observation: bool,
    observations: watch::Sender<()>,
    /// Why the guest does not run, and since when.
    pause: Option<(PauseReason, UnixMillis)>,
    /// The disk that found no space on the host the last time that one failed.
    full: Option<DeviceSlot>,
    /// When to try whether there is space again.
    retry_at: Option<Millis>,
    /// Held while somebody tells the guest its keys and its name. Otherwise older ones could be the last
    /// that it hears.
    telling: Arc<Mutex<()>>,
    /// The keys that the guest took last.
    keys: Option<Vec<String>>,
    /// The guest may have started again since it answered about them, and not every one still has its
    /// keys then.
    has_restarted: bool,
    unmet: Option<Unmet>,
    hints: Vec<Hint>,
    /// Somebody on the host asked the guest to shut down, or told the VMM to quit.
    host_stops: bool,
    cause: Option<StopCause>,
    /// Ends the connection, and with it everything that the guest asked for through it.
    task: JoinSet<()>,
}

/// Why the guest did not take its keys and its name the last time that it heard of them.
struct Unmet {
    refusal: AgentRefusal,
    why: String,
    since: UnixMillis,
    /// It was ready by then, so it does not make their user any more.
    was_ready: bool,
}

pub struct Heard {
    pub run: Incarnation,
    pub agent: AgentStatus,
    /// The proxy was there to tell of it.
    pub greeted: bool,
    /// Nothing can reach the agent any more, however well it is.
    pub lost_vsock: bool,
    /// The proxy was there and is gone.
    pub lost: bool,
    pub waiting_for_observation: bool,
}

impl State {
    fn control_link(&self, vm: VmId, run: Option<Incarnation>) -> Result<Option<&Link>, Problem> {
        let Some(link) = self.links.get(&vm) else {
            return Ok(None);
        };
        if Some(link.run) != run {
            return Err(Problem::new(
                roost_api::ProblemCode::Conflict,
                "the VM has restarted",
            ));
        }
        if link.is_foreign {
            return Err(Problem::new(roost_api::ProblemCode::Unavailable, FOREIGN));
        }
        Ok(Some(link))
    }
}

impl Link {
    /// Whether it belongs to this run of the VM and not to one before.
    pub fn is_of(&self, unit: &UnitState) -> bool {
        Some(self.run) == unit.incarnation
    }

    pub fn is_of_run(&self, run: Incarnation) -> bool {
        self.run == run
    }

    /// A proxy that comes back tells of the agent again if it knows one, and says nothing if not.
    fn lose(&mut self, now: UnixMillis) {
        self.lost = true;
        self.ports_since = None;
        self.lose_observation(now);
        if matches!(self.agent.state, AgentState::Connected | AgentState::Ready) {
            let reason = "the proxy of the VM is gone".into();
            self.hear(AgentEvent::Lost { reason }, now);
        }
    }

    fn lose_observation(&mut self, now: UnixMillis) {
        self.since = now;
        self.waiting_for_observation = true;
        self.run_state = RunState::Unknown;
        self.pause = None;
        self.retry_at = None;
        self.full = None;
    }

    fn note(&mut self, event: VmmEvent, now: UnixMillis) {
        match event {
            VmmEvent::Observed(observed) if observed.incarnation == self.run => {
                self.waiting_for_observation = false;
                self.is_in(observed.run, now);
                self.observations.send_replace(());
            }
            VmmEvent::Observed(_) | VmmEvent::ControlLost { .. } => self.lose_observation(now),
            VmmEvent::State(state) if !self.waiting_for_observation => self.is_in(state, now),
            VmmEvent::Exited { cause } => self.is_in(RunState::Exited { cause }, now),
            VmmEvent::Hint(hint) => {
                self.lost_vsock |=
                    matches!(&hint, Hint::SidecarExited { role, .. } if role == "vsock");
                self.host_stops |= matches!(hint, Hint::HostStop { .. });
                self.has_restarted |= matches!(hint, Hint::Reset { .. });
                if let Hint::BlockIoError { slot, no_space } = &hint {
                    self.full = no_space.then(|| slot.clone());
                }
                if self.hints.len() == MAX_HINTS {
                    self.hints.remove(0);
                }
                self.hints.push(hint);
            }
            VmmEvent::Agent(event) => self.hear(event, now),
            _ => {}
        }
    }

    /// What tells whether somebody uses the guest.
    pub fn guest(&self, may_have_card: bool) -> Run {
        if self.is_foreign {
            return Run::Foreign;
        }
        if self.lost || !self.greeted || self.waiting_for_observation {
            return Run::Unheard;
        }
        Run::Up(Guest {
            state: match self.run_state {
                RunState::Unknown => return Run::Unheard,
                RunState::Running => GuestState::Running,
                RunState::Paused { .. } => GuestState::Paused,
                _ => GuestState::Unsettled,
            },
            agent_is_ready: self.agent.state == AgentState::Ready,
            report: self.report,
            ports: match self.ports_since {
                _ if !may_have_card => Ports::None,
                Some(since) => Ports::WatchedSince(since),
                None => Ports::Unwatched,
            },
        })
    }

    fn is_in(&mut self, state: RunState, now: UnixMillis) {
        if state == RunState::Unknown {
            self.lose_observation(now);
            return;
        }
        if self.run_state != state {
            // A guest that is paused reports nothing, so when it goes on, an old report would look as
            // if the proxy hung.
            self.report = None;
        }
        self.run_state = state.clone();
        self.pause = match state {
            RunState::Paused { reason } => {
                let before = self.pause.take().filter(|(before, _)| *before == reason);
                before.or(Some((reason, now)))
            }
            RunState::Exited { cause } => {
                self.cause = Some(cause);
                None
            }
            _ => None,
        };
    }

    /// The disk that stopped the guest because the host has no space for it.
    fn full_disk(&self) -> Option<&DeviceSlot> {
        match &self.pause {
            Some((PauseReason::IoError(slot), _)) => {
                self.full.as_ref().filter(|full| *full == slot)
            }
            _ => None,
        }
    }

    fn hear(&mut self, event: AgentEvent, now: UnixMillis) {
        let before = self.agent.state;
        match event {
            AgentEvent::Connected { version } => {
                self.agent.state = AgentState::Connected;
                self.agent.version = Some(version);
                self.has_restarted = true;
            }
            AgentEvent::Ready { version, .. } => {
                self.agent.state = AgentState::Ready;
                self.agent.version = Some(version);
            }
            AgentEvent::Report(report) => {
                if self.agent.state != AgentState::Ready {
                    self.agent.state = AgentState::Connected;
                }
                self.agent.version = Some(report.agent.version);
                self.agent.user = report.login;
                self.nics = report.nics;
                self.agent.addresses.clear();
                for address in self.nics.iter().flat_map(|nic| &nic.addresses) {
                    // The cards of a bond have the same.
                    if !self.agent.addresses.contains(address) {
                        self.agent.addresses.push(address.clone());
                    }
                }
            }
            AgentEvent::Lost { reason } => {
                self.agent.state = AgentState::Lost;
                self.agent.reason = Some(reason);
                // The guest may have others by the time it is back.
                self.agent.addresses.clear();
                self.nics.clear();
                self.report = None;
            }
            _ => {}
        }
        if self.agent.state != AgentState::Lost {
            self.agent.reason = None;
        }
        if self.agent.state != before {
            self.agent.since = Some(now);
        }
    }
}

impl Node {
    /// Whether the run has a link. A VM that is down needs none.
    pub fn is_adopted(&self, vm: VmId, unit: Option<&UnitState>) -> bool {
        let Some(run) = unit.and_then(|unit| unit.incarnation) else {
            return true;
        };
        let state = self.state();
        state.links.get(&vm).is_some_and(|link| link.run == run)
    }

    /// Does not wait for the proxy, which may be hung.
    pub fn adopt(self: &Arc<Self>, vm: VmId, unit: &UnitState) {
        let Some(run) = unit.incarnation else {
            return;
        };
        let (sender, client) = watch::channel(None);
        let host = self.deps.host.clone();
        let closer = self.closers.of(vm);
        let node = Arc::downgrade(self);
        let connect = async move {
            loop {
                let role = ClientRole::Controller;
                let connected =
                    CtlClient::connect_with(host.clone(), vm, role, closer.clone()).await;
                let error = match connected {
                    Ok((client, _)) if client.hello().incarnation != run => break,
                    Ok((client, events)) => {
                        let may_ask = node.upgrade().is_some_and(|node| {
                            let may_ask = node.guests_may_ask();
                            node.note_return(vm, run);
                            node.note_link(vm, run, |link| {
                                link.greeted = true;
                                link.is_foreign = false;
                                link.may_ask = may_ask;
                            });
                            may_ask
                        });
                        allow(&client, run, may_ask).await;
                        sender.send_replace(Some(client.clone()));
                        match follow(&node, vm, run, &client, events).await {
                            Ok(()) => break,
                            Err(error) => error,
                        }
                    }
                    Err(error) => error,
                };
                tracing::debug!(%vm, %error, "cannot control the VM");
                if matches!(error, CtlError::Version) {
                    sender.send_replace(None);
                    let Some(node) = node.upgrade() else { return };
                    node.note_link(vm, run, |link| link.is_foreign = true);
                }
                sleep(RETRY).await;
            }
            // The unit runs something else by now.
            if let Some(node) = node.upgrade() {
                node.unlink(vm, run);
                node.changed.notify_one();
            }
        };
        let mut link = Link {
            run,
            launch: unit.generation,
            since: self.deps.clock.now(),
            client,
            greeted: false,
            lost: false,
            is_foreign: false,
            may_ask: self.guests_may_ask(),
            agent: AgentStatus::default(),
            nics: Vec::new(),
            report: None,
            ports_since: None,
            lost_vsock: false,
            run_state: RunState::Unknown,
            waiting_for_observation: !self.deps.backends.is_fake(),
            observations: watch::channel(()).0,
            pause: None,
            full: None,
            retry_at: None,
            telling: Arc::default(),
            keys: None,
            has_restarted: false,
            unmet: None,
            hints: Vec::new(),
            host_stops: false,
            cause: None,
            task: JoinSet::new(),
        };
        // The first greeting or refusal may be the only one the proxy sends.
        let mut state = self.state();
        link.task.spawn(connect);
        state.links.insert(vm, link);
    }

    pub fn unlink(&self, vm: VmId, run: Incarnation) {
        let mut state = self.state();
        if state.links.get(&vm).is_some_and(|link| link.run == run) {
            state.links.remove(&vm);
        }
    }

    fn note_link(&self, vm: VmId, run: Incarnation, note: impl FnOnce(&mut Link)) {
        let mut state = self.state();
        if let Some(link) = state.links.get_mut(&vm).filter(|link| link.run == run) {
            note(link);
        }
    }

    /// The proxy is there again. It knows whether somebody has used a port since it started, and not
    /// whether that was meanwhile. Whoever was logged in may be gone by now.
    fn note_return(&self, vm: VmId, run: Incarnation) {
        let now = self.deps.clock.monotonic();
        let mut state = self.state();
        let State { links, watches, .. } = &mut *state;
        let link = links.get_mut(&vm).filter(|link| link.run == run);
        if link.is_some_and(|link| std::mem::take(&mut link.lost)) {
            watches.entry(vm).or_default().usage.start_over(now);
        }
    }

    /// What an event says about whether somebody uses the guest.
    fn note_use(&self, vm: VmId, run: Incarnation, event: &VmmEvent) {
        let (wall, now) = (self.deps.clock.now(), self.deps.clock.monotonic());
        let mut state = self.state();
        let State { links, watches, .. } = &mut *state;
        let Some(link) = links.get_mut(&vm).filter(|link| link.run == run) else {
            return;
        };
        let usage = &mut watches.entry(vm).or_default().usage;
        match event {
            VmmEvent::Ports(PortEvent::Watched) if link.ports_since.is_none() => {
                link.ports_since = Some(now);
            }
            // Nobody knows when that was.
            VmmEvent::Ports(PortEvent::UsedBefore) => usage.start_over(now),
            VmmEvent::Ports(PortEvent::Used) => usage.used(VmUse::Port, now, wall),
            VmmEvent::Agent(AgentEvent::Report(report)) => {
                link.report = Some(Report {
                    at: now,
                    activity: report.activity,
                });
            }
            _ => {}
        }
    }

    fn guests_may_ask(&self) -> bool {
        let fleet = self.deps.late.fleet();
        fleet.is_ok_and(|fleet| fleet.own_settings().guest_api)
    }

    /// Tells the proxies when the owner of the node changed what guests may do.
    pub async fn refresh_policies(&self, may_ask: bool) {
        let mut changed = Vec::new();
        for link in self.state().links.values_mut() {
            let client = link.client.borrow().clone();
            if let (Some(client), true) = (client, link.may_ask != may_ask) {
                link.may_ask = may_ask;
                changed.push((client, link.run));
            }
        }
        for (client, run) in changed {
            allow(&client, run, may_ask).await;
        }
    }

    /// The permit already names the run observed by the unit manager. Asking for
    /// every unit again per guest would repeat an expensive scan for each poll.
    pub fn process_client(&self, vm: VmId, run: Incarnation) -> Result<CtlClient, Problem> {
        let unavailable = || {
            Problem::new(
                roost_api::ProblemCode::Unavailable,
                "the guest agent is not ready",
            )
        };
        let state = self.state();
        let link = state.control_link(vm, Some(run))?.ok_or_else(unavailable)?;
        if let Some((reason, _)) = &link.pause {
            return Err(Problem::new(
                roost_api::ProblemCode::Conflict,
                pause::explain_pause(reason),
            ));
        }
        if link.lost || link.waiting_for_observation || link.agent.state != AgentState::Ready {
            return Err(unavailable());
        }
        let client = link.client.borrow().clone().ok_or_else(unavailable)?;
        let hello = client.hello();
        if hello.incarnation != run || hello.vm != vm || hello.generation != link.launch {
            return Err(Problem::new(
                roost_api::ProblemCode::Conflict,
                "the VM has restarted",
            ));
        }
        Ok(client)
    }

    pub async fn client(&self, vm: VmId) -> Result<CtlClient, BackendError> {
        let link = self.state().links.get(&vm).map(|link| link.client.clone());
        let mut client = link.ok_or_else(BackendError::control_lost)?;
        let answered = tokio::time::timeout(PATIENCE, client.wait_for(Option::is_some)).await;
        match answered {
            Ok(Ok(client)) => client.clone().ok_or_else(BackendError::control_lost),
            _ => Err(BackendError::control_lost()),
        }
    }

    pub async fn command(&self, vm: VmId, command: VmmCommand) -> Result<Ack, BackendError> {
        let client = self.client(vm).await?;
        client.command(command, ANSWER).await
    }

    pub fn check_command(
        &self,
        unit: &UnitState,
        definition: &Definition,
        cap: Cap,
    ) -> Result<(), Problem> {
        self.state().control_link(unit.vm, unit.incarnation)?;
        self.check_cap(unit, definition, cap)
    }

    /// Whether a VM that runs can do something. Its own VMM counts, which may be older than the one
    /// that this node would start now.
    pub fn check_cap(
        &self,
        unit: &UnitState,
        definition: &Definition,
        cap: Cap,
    ) -> Result<(), Problem> {
        let state = self.state();
        let link = state.links.get(&unit.vm).filter(|link| link.is_of(unit));
        let client = link.map(|link| link.client.borrow());
        let hello = client.and_then(|client| client.as_ref().map(CtlClient::hello));
        let has = match hello {
            Some(hello) if hello.caps.contains(&cap) => Ok(()),
            Some(hello) => Err(cap.lack_on(&hello.backend, &hello.caps, None)),
            None => self.platform.offer_for(definition)?.has(cap),
        };
        has.map_err(|why| Problem::unsupported(vec![FieldError::unsupported("", why)]))
    }

    /// Whether somebody can ask the guest to shut down. If not, a stop would cut it off after the
    /// caller was told that it is a graceful one.
    pub fn check_graceful(
        &self,
        unit: &UnitState,
        definition: &Definition,
        graceful: Millis,
    ) -> Result<(), Problem> {
        if graceful == Millis(0) {
            return Ok(());
        }
        {
            let state = self.state();
            let link = state.control_link(unit.vm, unit.incarnation)?;
            if link.map_or(!self.deps.backends.is_fake(), |link| {
                link.lost || link.waiting_for_observation
            }) {
                return Err(Problem::new(
                    roost_api::ProblemCode::Unavailable,
                    "cannot confirm whether the guest can shut down gracefully, wait for control to return or explicitly force a stop",
                ));
            }
            if let Some((reason, _)) = link.and_then(|link| link.pause.as_ref()) {
                // An accepted power-button press may only wake a sleeping guest.
                // The stop ladder cuts power when the shutdown deadline expires.
                let why = pause::explain_pause(reason);
                return Err(Problem::new(
                    roost_api::ProblemCode::Conflict,
                    format!("{why}. A paused guest cannot shut down gracefully"),
                )
                .with_hint("Use `roost vm stop --force` only if a power cut is acceptable"));
            }
            if link.is_some_and(|link| link.agent.state == AgentState::Ready) {
                return Ok(());
            }
        }
        self.check_cap(unit, definition, Cap::AcpiShutdown)
    }

    /// What only the VMM and the guest's agent know.
    pub fn link_status(
        &self,
        vm: VmId,
        unit: Option<&UnitState>,
    ) -> (AgentStatus, Vec<NicReport>, Vec<Condition>) {
        let state = self.state();
        let is_current = |link: &&Link| unit.is_some_and(|unit| link.is_of(unit));
        let link = state.links.get(&vm).filter(is_current);
        let Some(link) = link else {
            return (AgentStatus::default(), Vec::new(), Vec::new());
        };
        // The fake backend starts no proxy that could answer.
        let never_came = link.client.borrow().is_none() && !self.deps.backends.is_fake();
        let is_silent = link.waiting_for_observation || link.lost || never_came;
        let now = self.deps.clock.now();
        let silent =
            (link.is_foreign || (is_silent && now > link.since.after(SILENCE))).then(|| {
                Condition {
                    kind: "control".into(),
                    ok: false,
                    message: match link.is_foreign {
                        true => FOREIGN,
                        false => "the proxy of the VM does not answer; the VM itself may run well",
                    }
                    .into(),
                    since: link.since,
                }
            });
        let unmet = link.unmet.as_ref().map(|unmet| Condition {
            kind: "guestSettings".into(),
            ok: false,
            message: format!(
                "the guest did not take its SSH keys or its name: {}",
                unmet.why
            ),
            since: unmet.since,
        });
        let conditions = silent.into_iter().chain(unmet).collect();
        (link.agent.clone(), link.nics.clone(), conditions)
    }

    /// Opening a stream does not grant access to disk names or storage pools.
    pub fn pause_for_stream(&self, unit: &UnitState) -> Option<&'static str> {
        let state = self.state();
        let link = state.links.get(&unit.vm).filter(|link| link.is_of(unit))?;
        let (reason, _) = link.pause.as_ref()?;
        Some(pause::explain_pause(reason))
    }

    /// What there is to say about a guest that is paused. `None` if it is not.
    pub fn pause(&self, row: &VmRow, run: Incarnation) -> Option<Vec<Condition>> {
        let state = self.state();
        let link = state.links.get(&row.id).filter(|link| link.run == run)?;
        let (reason, since) = link.pause.as_ref()?;
        let PauseReason::IoError(slot) = reason else {
            return Some(vec![Condition {
                kind: "paused".into(),
                ok: false,
                message: pause::explain_pause(reason).into(),
                since: *since,
            }]);
        };
        let spec = (row.running.as_ref()).map_or(row.spec(), |running| &running.spec);
        let mut disks = spec.disks.iter();
        let disk = disks.find(|(name, _)| DeviceSlot::disk(name) == *slot);
        let named = disk.map_or_else(|| slot.to_string(), |(name, _)| name.to_string());
        let message = match (link.full_disk(), disk) {
            (Some(_), Some((_, disk))) => format!(
                "the host has no space left in the pool {} for the disk {named}, so the guest is \
                 paused; it goes on by itself when there is some",
                disk.storage
            ),
            _ => format!(
                "the host cannot read or write the disk {named}, so the guest is paused; the log \
                 of the host says why, and `roost vm reset` or `roost vm stop --force` is the way on"
            ),
        };
        Some(vec![Condition {
            kind: "disks".into(),
            ok: false,
            message,
            since: *since,
        }])
    }

    /// Lets the guests go on that wait for space. One that finds none is paused again before it
    /// notices.
    pub fn retry_full_disks(self: &Arc<Self>, now: Millis) {
        let mut due = Vec::new();
        for (vm, link) in &mut self.state().links {
            if link.full_disk().is_none() {
                link.retry_at = None;
            } else if link.retry_at.is_none_or(|at| at <= now) {
                if link.retry_at.is_some()
                    && !link.lost
                    && !link.waiting_for_observation
                    && let Some(disk) = link.full_disk()
                    && let Some(client) = link.client.borrow().clone()
                {
                    let command = VmmCommand::RetryDisk {
                        incarnation: link.run,
                        disk: disk.clone(),
                    };
                    due.push((*vm, client, command));
                }
                link.retry_at = Some(now.saturating_add(SPACE_AGAIN));
            }
        }
        for (vm, client, command) in due {
            tokio::spawn(async move {
                if let Err(error) = client.command(command, ANSWER).await {
                    tracing::debug!(%vm, %error, "cannot let a guest go on");
                }
            });
        }
    }

    /// What the proxy said of the agent in the present run of the VM.
    pub fn heard(&self, vm: VmId) -> Option<Heard> {
        let state = self.state();
        state.links.get(&vm).map(|link| Heard {
            run: link.run,
            agent: link.agent.clone(),
            greeted: link.greeted,
            lost_vsock: link.lost_vsock,
            lost: link.lost,
            waiting_for_observation: link.waiting_for_observation,
        })
    }

    /// Tells the guest of a VM that runs which keys count now. One whose agent is not there yet hears
    /// it as soon as it is.
    pub async fn tell_keys(self: &Arc<Self>, vm: VmId, unit: &UnitState) {
        let link = self.client_if(unit, |link| {
            matches!(link.agent.state, AgentState::Connected | AgentState::Ready)
        });
        let Some((run, client)) = link else { return };
        if let Err(error) = tell(&Arc::downgrade(self), vm, run, &client).await {
            tracing::warn!(%vm, %error, "cannot tell a guest that its SSH keys changed");
        }
    }

    /// The way to the proxy of a run that roostd hears, if that is as asked for.
    fn client_if(
        &self,
        unit: &UnitState,
        is_wanted: impl Fn(&Link) -> bool,
    ) -> Option<(Incarnation, CtlClient)> {
        let state = self.state();
        let link = state.links.get(&unit.vm).filter(|link| link.is_of(unit))?;
        let client = link.client.borrow().clone()?;
        is_wanted(link).then_some((link.run, client))
    }

    /// Lets a VM that runs have the disks that became larger, if its VMM can do that. What it does
    /// not get now waits for its next start.
    pub async fn grow_disks(self: &Arc<Self>, vm: VmId, unit: &UnitState) -> Result<(), Problem> {
        let row = self.row(vm).await?.record;
        let running = row.running.as_ref();
        let running = running.filter(|running| running.launch == unit.generation);
        // Before the host has made a volume larger, its VMM has no business doing so.
        let Some(running) = running.filter(|_| row.definition.applied) else {
            return Ok(());
        };
        let mut wanted = grown(&running.disks, &row.definition.disks);
        wanted.retain(|name, _| {
            let disk = running.spec.disks.get(name);
            disk.is_some_and(|disk| !disk.read_only)
        });
        if wanted.is_empty()
            || self
                .check_cap(unit, &row.definition, Cap::DiskGrow)
                .is_err()
        {
            return Ok(());
        }
        let Some((_, client)) = self.client_if(unit, |_| true) else {
            return Ok(());
        };
        let mut grown = Vec::new();
        for (name, size) in wanted {
            let disk = DeviceSlot::disk(&name);
            let answer = client.command(VmmCommand::GrowDisk { disk, size }, ANSWER);
            match answer.await {
                Ok(_) => grown.push((name, size)),
                Err(error) => {
                    tracing::warn!(%vm, disk = %name, %error, "a disk grows at the next start");
                }
            }
        }
        self.note_growth(vm, unit.generation, grown).await
    }

    async fn note_growth(
        self: &Arc<Self>,
        vm: VmId,
        launch: Generation,
        grown: Vec<(Name, GiB)>,
    ) -> Result<(), Problem> {
        let write = self.deps.store.write(move |tx| {
            let Some(Versioned { version, record }) = tx.get::<VmRow>(&vm.to_string())? else {
                return Ok(());
            };
            let mut row = record;
            let running = row.running.as_mut();
            let Some(running) = running.filter(|running| running.launch == launch) else {
                return Ok(());
            };
            for (name, size) in &grown {
                if let Some(disk) = running.disks.get_mut(name) {
                    disk.size = Some(*size);
                }
                let asked = row.definition.spec.disks.get(name).map(|disk| disk.size);
                // A volume says itself how large it is.
                let asked = asked.filter(|asked| asked.is_none_or(|asked| asked == *size));
                if let Some((disk, asked)) = running.spec.disks_mut().get_mut(name).zip(asked) {
                    disk.size = asked;
                }
            }
            tx.put(&row, Expect::Version(version)).map(drop)
        });
        Ok(write.await?)
    }

    /// Whether these are the keys that the guest that runs took last.
    pub fn took_keys(&self, unit: &UnitState, keys: &[String]) -> bool {
        let state = self.state();
        let link = state.links.get(&unit.vm).filter(|link| link.is_of(unit));
        link.is_some_and(|link| link.keys.as_deref() == Some(keys))
    }

    /// Whether the guest has them now, as far as it has said.
    pub fn guest_keys(&self, unit: &UnitState, keys: &[String]) -> GuestKeys {
        let state = self.state();
        let link = state.links.get(&unit.vm).filter(|link| link.is_of(unit));
        let Some(link) = link.filter(|link| !link.has_restarted) else {
            return GuestKeys::Pending;
        };
        match &link.unmet {
            // A guest that boots for the first time may not have made their user yet, and hears of them
            // again once it is ready.
            Some(unmet) if !unmet.was_ready && unmet.refusal == AgentRefusal::NotFound => {
                GuestKeys::Pending
            }
            Some(_) => GuestKeys::Refused,
            None if link.keys.as_deref() == Some(keys) => GuestKeys::Taken,
            None => GuestKeys::Pending,
        }
    }

    /// Whether the proxy may still tell something about the VM.
    pub fn is_heard(&self, vm: VmId) -> bool {
        let state = self.state();
        let link = state.links.get(&vm);
        link.is_some_and(|link| !link.lost && link.greeted)
    }

    /// Waits for what the proxy of a VM that ended said last. It hears of the end later than
    /// systemd, and only it knows whether the VMM was told to quit.
    pub async fn hear_out(&self, vm: VmId) {
        let silent = async {
            while self.is_heard(vm) {
                sleep(Duration::from_millis(10)).await;
            }
        };
        let _ = tokio::time::timeout(LAST_WORDS, silent).await;
    }

    /// Why a run ended, as far as the host and its proxy have told.
    pub fn cause(&self, vm: VmId, exit: &ExitRecord) -> StopCause {
        let info = ExitInfo {
            code: exit.code,
            signal: exit.signal,
            oom: exit.oom,
        };
        let state = self.state();
        let link = state.links.get(&vm);
        let link = link.filter(|link| link.run == exit.incarnation);
        let seen = link.and_then(|link| link.cause.clone());
        // A proxy runs as the account of the VM, so what systemd saw comes first.
        let cause = info.cause().or(seen);
        let hints = link.map_or(&[][..], |link| &link.hints);
        cause.unwrap_or_else(|| info.explain(hints))
    }

    /// Whether the guest of a run that ended with this `cause` shut down, and not because of the host.
    /// The proxy knows of a request by the host that could not be noted with the exit.
    /// `was_asked` says that this node asked the guest.
    pub fn guest_went_down(
        &self,
        vm: VmId,
        run: Incarnation,
        cause: &StopCause,
        was_asked: bool,
    ) -> bool {
        let state = self.state();
        let link = state.links.get(&vm);
        let Some(link) = link.filter(|link| link.run == run && !link.host_stops) else {
            return false;
        };
        let client = link.client.borrow();
        let caps = client.as_ref().map(|client| client.hello().caps);
        // Whoever ends the VMM in another way can leave the same exit code, so what the backend can
        // tell apart has to be certain.
        let can_tell = caps.is_none_or(|caps| caps.contains(&Cap::GuestShutdownEvent));
        *cause == StopCause::GuestPoweroff || (was_asked && !can_tell)
    }
}

async fn allow(client: &CtlClient, run: Incarnation, self_enabled: bool) {
    let policy = GuestPolicy {
        incarnation: run,
        self_enabled,
        budget: GuestBudget::default(),
    };
    client.set_guest_policy(policy).await;
}

/// Tells the agent of a guest who may log in, and what the guest is called, whenever it is there or
/// ready. A proxy can say that as often as it likes, and still has one command to answer and one
/// line in the log.
async fn introduce(
    node: Weak<Node>,
    vm: VmId,
    run: Incarnation,
    client: CtlClient,
    there: Arc<Notify>,
) {
    let mut has_failed = false;
    loop {
        there.notified().await;
        if node.strong_count() == 0 {
            return;
        }
        if let Err(error) = tell(&node, vm, run, &client).await
            && !std::mem::replace(&mut has_failed, true)
        {
            tracing::warn!(%vm, %error, "cannot tell a guest its SSH keys and its name");
        }
    }
}

/// Does not keep the node alive while the guest takes its time.
async fn tell(
    node: &Weak<Node>,
    vm: VmId,
    run: Incarnation,
    client: &CtlClient,
) -> Result<(), BackendError> {
    let mut telling = None;
    if let Some(node) = node.upgrade() {
        node.note_link(vm, run, |link| telling = Some(Arc::clone(&link.telling)));
    }
    let telling = telling.ok_or_else(BackendError::control_lost)?;
    let _turn = telling.lock().await;
    let mut was_ready = false;
    let row = match node.upgrade() {
        Some(node) => {
            node.note_link(vm, run, |link| {
                was_ready = link.agent.state == AgentState::Ready;
            });
            node.row(vm).await
        }
        None => return Err(BackendError::control_lost()),
    };
    let row = row.map_err(|problem| BackendError::bug(problem.to_string()))?;
    let row = row.record;
    // What waits for the next start is not for this run. Whoever takes a key away does not want to
    // wait for that, and the guest need not.
    let spec = (row.running.as_ref()).map_or(row.spec(), |running| &running.spec);
    let keys = row.spec().ssh_keys().to_vec();
    let metadata = GuestMetadata {
        ssh_authorized_keys: keys.clone(),
        ..metadata(&row, spec)
    };
    let command = VmmCommand::Agent(AgentCommand::SetMetadata(metadata));
    let answer = client.command(command, ANSWER).await.map(drop);
    if let Some(node) = node.upgrade() {
        let now = node.deps.clock.now();
        node.note_link(vm, run, |link| match &answer {
            Ok(()) => {
                (link.keys, link.unmet) = (Some(keys), None);
                link.has_restarted = false;
            }
            Err(error) => {
                // What the guest said before still holds if it said nothing now.
                if let ErrorKind::AgentRefused(refusal) = error.kind {
                    link.has_restarted = false;
                    link.unmet = Some(Unmet {
                        refusal,
                        why: error.message.clone(),
                        since: link.unmet.as_ref().map_or(now, |unmet| unmet.since),
                        was_ready,
                    });
                }
            }
        });
    }
    answer
}

async fn follow(
    this: &Weak<Node>,
    vm: VmId,
    run: Incarnation,
    client: &CtlClient,
    mut events: CtlEvents,
) -> Result<(), CtlError> {
    let mut guests = JoinSet::new();
    let there = Arc::new(Notify::new());
    let introduction = introduce(
        Weak::clone(this),
        vm,
        run,
        client.clone(),
        Arc::clone(&there),
    );
    guests.spawn(introduction);
    while let Some(event) = events.next().await {
        while guests.try_join_next().is_some() {}
        let Some(node) = this.upgrade() else {
            return Ok(());
        };
        match event {
            CtlEvent::Back(EndpointHello { incarnation, .. }) if incarnation != run => {
                return Ok(());
            }
            CtlEvent::Back(_) => node.note_return(vm, run),
            CtlEvent::Lost => {
                let now = node.deps.clock.now();
                node.note_link(vm, run, |link| link.lose(now));
                // It may be the end of the VM, which a look at the unit tells.
                node.changed.notify_one();
            }
            CtlEvent::Event(event) => {
                // Someone may need to log in before the guest is ready, and the user may
                // only exist once it is.
                let introduce = matches!(
                    event,
                    VmmEvent::Agent(AgentEvent::Connected { .. } | AgentEvent::Ready { .. })
                );
                // A concurrent key change must see the agent by the time the introduction
                // can read the old keys, or neither will send the new ones.
                let now = node.deps.clock.now();
                node.note_use(vm, run, &event);
                node.note_link(vm, run, |link| link.note(event, now));
                if introduce {
                    there.notify_one();
                }
            }
            CtlEvent::Guest(connection) => match node.deps.late.workload() {
                Ok(workload) => {
                    guests.spawn(async move {
                        workload.attach(vm, run, Box::new(connection)).await;
                    });
                }
                Err(problem) => tracing::warn!(%vm, %problem, "cannot serve a guest"),
            },
            CtlEvent::Refused(refused) => {
                let refusals = GuestRefusals {
                    vm,
                    reason: refused.reason,
                    method: refused.method,
                    path_prefix: refused.path_prefix,
                    count: refused.count,
                };
                let written = match node.deps.late.workload() {
                    Ok(workload) => workload.refused(refusals).await,
                    Err(problem) => Err(problem),
                };
                if let Err(problem) = written {
                    tracing::warn!(%vm, %problem, "cannot audit what a guest was refused");
                }
            }
        }
    }
    // We still hold a client. Only an incompatible greeting closes the event stream this early.
    Err(CtlError::Version)
}

/// `step` is the last thing that was done to stop the VM, if anything was. The proxy may be gone
/// before it could tell.
pub fn explain(cause: &StopCause, step: Option<StopStep>, requested: bool) -> (StopReason, String) {
    let requested = requested || step.is_some();
    let (reason, detail) = match cause {
        StopCause::Indistinguishable(_) | StopCause::HostRequested { .. }
            if step == Some(StopStep::GaveUp) =>
        {
            let detail =
                "the guest did not shut down when it was asked to, so the VMM was told to quit";
            (StopReason::Forced, detail.into())
        }
        StopCause::Indistinguishable(_)
            if matches!(step, Some(StopStep::Quit | StopStep::Kill)) =>
        {
            (StopReason::Forced, "the VMM was told to quit".into())
        }
        StopCause::Indistinguishable(_) if requested && step.is_none() => (
            StopReason::Requested,
            "it stopped after it was asked to; roost cannot tell whether the guest finished".into(),
        ),
        StopCause::GuestPoweroff | StopCause::Indistinguishable(_) if requested => (
            StopReason::Requested,
            "the VM was asked to stop, and did".into(),
        ),
        StopCause::GuestPoweroff => (StopReason::Guest, "the guest shut itself down".into()),
        StopCause::GuestReset => (StopReason::Guest, "the guest restarted".into()),
        StopCause::Indistinguishable(_) => (
            StopReason::Guest,
            "the VMM ended without an error, probably because the guest shut down".into(),
        ),
        StopCause::GuestPanic { info } => (
            StopReason::GuestPanic,
            info.clone()
                .unwrap_or_else(|| "the guest's kernel panicked".into()),
        ),
        StopCause::HostRequested {
            mode: StopMode::Acpi,
        } => (
            StopReason::Requested,
            "the VM was asked to stop, and did".into(),
        ),
        StopCause::HostRequested { .. } => (StopReason::Forced, "the VMM was told to quit".into()),
        StopCause::Killed { signal } if requested => {
            (StopReason::Forced, format!("signal {signal} ended the VMM"))
        }
        StopCause::Killed { signal } => (
            StopReason::Crashed,
            format!("signal {signal} ended the VMM, and nobody here sent it"),
        ),
        StopCause::VmmCrashed { code, signal } => (
            StopReason::Crashed,
            match (code, signal) {
                (Some(code), _) => format!("the VMM exited with status {code}"),
                (_, Some(signal)) => format!("signal {signal} ended the VMM"),
                _ => "the VMM crashed".into(),
            },
        ),
        StopCause::WatchdogFired => (
            StopReason::Crashed,
            "the guest hung, and its watchdog ended it".into(),
        ),
        StopCause::OomKilled => (StopReason::OutOfMemory, "the host ran out of memory".into()),
        StopCause::LaunchFailed { stage } => (
            StopReason::LaunchFailed,
            format!("the start failed in the stage {stage:?}").to_lowercase(),
        ),
        StopCause::HostShutdown => (StopReason::HostShutdown, "the host went down".into()),
        StopCause::VmmFault { detail } => (
            StopReason::Crashed,
            detail
                .clone()
                .unwrap_or_else(|| "the VMM found an error in itself".into()),
        ),
        StopCause::SidecarExited { role } => (StopReason::Crashed, format!("{role} ended")),
        _ => (StopReason::Unknown, "nobody knows why the VM ended".into()),
    };
    (reason, detail)
}
