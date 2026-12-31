//! What one step does. A task has exactly one effect in flight, and ignores answers to anything
//! else.

use std::collections::VecDeque;

use roost_api::{Problem, ProblemCode};
use roost_fleet_core::ImageFacts;
use roost_privd_proto::{
    ActiveState, CoreRequest, HostRefusal, HostReply, HostRequest, HostResult, RefusalKind,
    StorageRequest, UnitState, UnitVerb, VolumeOp,
};
use roost_spec::ImageRef;
use roost_types::{Incarnation, Millis, VmId};
use roost_vmm_proto::{AgentCommand, BackendError, ErrorKind, VmmCommand};

use crate::{Effect, Errand, QUIT_GRACE, Rendered, SagaIn, host_problem, vmm_problem};

const POLL: Millis = Millis(500);
/// For everything that systemd should do at once. Longer waits have a limit of their own there.
const PATIENCE: Millis = Millis(60_000);

pub enum Progress {
    /// Empty when the input meant nothing.
    More(Option<Effect>),
    Done(Option<Rendered>),
    Failed(Problem),
}

fn more(effect: Effect) -> Progress {
    Progress::More(Some(effect))
}

const NOTHING: Progress = Progress::More(None);

#[derive(Clone, Debug)]
pub enum Task {
    Prepare(Prepare),
    Calls(Calls),
    /// One command to the running VMM. Must be safe to repeat.
    Vmm(VmmCommand),
    Start(Start),
    Up(Up),
    Down(Down),
    Ask(Ask),
    Leave(Leave),
    Abandon(Abandon),
    Errand(Errand),
}

impl Task {
    pub fn start(&mut self, now: Millis) -> Progress {
        match self {
            Self::Prepare(task) => task.next(),
            Self::Calls(task) => task.next(),
            Self::Vmm(command) => more(Effect::Vmm(command.clone())),
            Self::Start(task) => task.start(now),
            Self::Up(task) => task.start(now),
            Self::Down(task) => task.start(now),
            Self::Ask(task) => task.start(),
            Self::Leave(task) => task.start(now),
            Self::Abandon(task) => task.start(now),
            Self::Errand(errand) => more(Effect::Errand(*errand)),
        }
    }

    /// What to do in place of the wait that is in flight.
    pub fn hurry(&mut self, now: Millis, graceful: Millis) -> Option<Effect> {
        match self {
            Self::Down(task) => task.hurry(now, graceful),
            _ => None,
        }
    }

    pub fn feed(&mut self, now: Millis, input: SagaIn) -> Progress {
        match (self, input) {
            (Self::Prepare(task), input) => task.feed(input),
            (Self::Calls(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Calls(task), SagaIn::Tick) => task.next(),
            (Self::Vmm(_), SagaIn::VmmReply(Ok(_))) => Progress::Done(None),
            (Self::Vmm(_), SagaIn::VmmReply(Err(error))) => Progress::Failed(vmm_problem(error)),
            (Self::Start(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Up(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Down(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Ask(_), SagaIn::VmmReply(answer)) => Ask::answered(answer.err()),
            (Self::Leave(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Abandon(task), SagaIn::Host(result)) => task.answered(now, result),
            (Self::Errand(_), SagaIn::Errand(Ok(()))) => Progress::Done(None),
            (Self::Errand(_), SagaIn::Errand(Err(problem))) => Progress::Failed(problem),
            (Self::Start(task), SagaIn::Tick) => task.waited(),
            (Self::Up(_) | Self::Down(_) | Self::Leave(_) | Self::Abandon(_), SagaIn::Tick) => {
                ask_for_states()
            }
            _ => NOTHING,
        }
    }
}

fn ask_for_states() -> Progress {
    more(Effect::Host(CoreRequest::UnitStates.into()))
}

/// Gets the images, then the volumes and the launch file that depend on them.
#[derive(Clone, Debug)]
pub struct Prepare {
    images: VecDeque<ImageRef>,
    facts: Vec<ImageFacts>,
}

impl Prepare {
    pub fn new(images: &[ImageRef]) -> Self {
        Self {
            images: images.iter().cloned().collect(),
            facts: Vec::new(),
        }
    }

    fn next(&self) -> Progress {
        more(match self.images.front() {
            Some(image) => Effect::EnsureImage(image.clone()),
            None => Effect::Render(self.facts.clone()),
        })
    }

    fn feed(&mut self, input: SagaIn) -> Progress {
        match input {
            SagaIn::Image(Ok(facts)) if !self.images.is_empty() => {
                self.images.pop_front();
                self.facts.push(facts);
                self.next()
            }
            SagaIn::Rendered(Ok(rendered)) => Progress::Done(Some(rendered)),
            SagaIn::Image(Err(problem)) | SagaIn::Rendered(Err(problem)) => {
                Progress::Failed(problem)
            }
            _ => NOTHING,
        }
    }
}

/// Requests in order. Each must be safe to repeat, because a crash may hide its answer.
#[derive(Clone, Debug)]
pub struct Calls {
    requests: VecDeque<HostRequest>,
    /// When to stop waiting for something that is still in use.
    busy_until: Option<Millis>,
}

impl Calls {
    pub fn new(requests: impl IntoIterator<Item = HostRequest>) -> Self {
        Self {
            requests: requests.into_iter().collect(),
            busy_until: None,
        }
    }

    fn next(&self) -> Progress {
        match self.requests.front() {
            Some(request) => more(Effect::Host(request.clone())),
            None => Progress::Done(None),
        }
    }

    fn answered(&mut self, now: Millis, result: HostResult) -> Progress {
        let Some(request) = self.requests.front() else {
            return NOTHING;
        };
        if let Err(refusal) = result
            && !(refusal.kind == RefusalKind::Missing && gives_up(request))
        {
            // The units of a VM take a moment to go down, and so does the one that read its disks.
            let until = *self.busy_until.get_or_insert(now.saturating_add(PATIENCE));
            let may_pass = gives_up(request) || starts(request);
            if refusal.kind == RefusalKind::Busy && may_pass && now < until {
                return more(Effect::Wait(POLL));
            }
            return Progress::Failed(host_problem(refusal));
        }
        self.requests.pop_front();
        self.busy_until = None;
        self.next()
    }
}

/// Lets go of something that a VM may still hold. Nothing to let go of is success.
fn gives_up(request: &HostRequest) -> bool {
    matches!(
        request,
        HostRequest::Core(CoreRequest::Forget { .. })
            | HostRequest::Storage(StorageRequest::Volume(
                VolumeOp::Detach { .. } | VolumeOp::Remove { .. }
            ))
    )
}

const fn starts(request: &HostRequest) -> bool {
    matches!(
        request,
        HostRequest::Core(CoreRequest::Unit {
            verb: UnitVerb::Start,
            ..
        })
    )
}

/// `None` when roost-privd could not be asked, which passes when it restarts.
fn state_of(vm: &VmId, result: HostResult) -> Option<Option<UnitState>> {
    match result {
        Ok(HostReply::Units(units)) => Some(units.into_iter().find(|unit| unit.vm == *vm)),
        _ => None,
    }
}

fn is_down(vm: &VmId, result: HostResult) -> bool {
    let state = state_of(vm, result);
    state.is_some_and(|state| state.is_none_or(|state| state.vmm.is_down()))
}

fn no_answer() -> Problem {
    let detail = "the host does not say whether the VM runs";
    Problem::new(ProblemCode::Unavailable, detail)
}

/// Starts the unit of a VM that is down. One that runs, or is on its way up, has nothing to gain
/// from another start.
#[derive(Clone, Debug)]
pub struct Start {
    vm: VmId,
    until: Millis,
    /// Empty until the unit is known to be down.
    calls: Option<Calls>,
}

impl Start {
    pub const fn new(vm: VmId) -> Self {
        Self {
            vm,
            until: Millis(0),
            calls: None,
        }
    }

    fn start(&mut self, now: Millis) -> Progress {
        self.until = now.saturating_add(PATIENCE);
        ask_for_states()
    }

    fn waited(&self) -> Progress {
        self.calls.as_ref().map_or_else(ask_for_states, Calls::next)
    }

    fn answered(&mut self, now: Millis, result: HostResult) -> Progress {
        if let Some(calls) = &mut self.calls {
            return calls.answered(now, result);
        }
        match state_of(&self.vm, result).map(|state| state.map(|state| state.vmm)) {
            Some(Some(ActiveState::Active | ActiveState::Activating)) => Progress::Done(None),
            Some(_) => {
                let vm = self.vm;
                let unit = |verb| CoreRequest::Unit { vm, verb }.into();
                // A failure of the run before would look like one of this run.
                let calls = Calls::new([UnitVerb::ResetFailed, UnitVerb::Start].map(unit));
                self.calls.insert(calls).next()
            }
            None if now < self.until => more(Effect::Wait(POLL)),
            None => Progress::Failed(no_answer()),
        }
    }
}

/// Ends a start that failed. Whatever failed, a VM that runs in spite of it is left alone: it may
/// have run before, and is what somebody asked for.
#[derive(Clone, Debug)]
pub struct Abandon {
    vm: VmId,
    until: Millis,
    killed: bool,
}

impl Abandon {
    pub const fn new(vm: VmId) -> Self {
        Self {
            vm,
            until: Millis(0),
            killed: false,
        }
    }

    fn start(&mut self, now: Millis) -> Progress {
        self.until = now.saturating_add(PATIENCE);
        ask_for_states()
    }

    fn answered(&mut self, now: Millis, result: HostResult) -> Progress {
        if self.killed {
            return match result {
                Err(refusal) if refusal.kind != RefusalKind::Missing => {
                    Progress::Failed(host_problem(refusal))
                }
                _ => Progress::Done(None),
            };
        }
        match state_of(&self.vm, result).map(|state| state.map(|state| state.vmm)) {
            Some(Some(ActiveState::Active)) => Progress::Done(None),
            Some(_) => {
                self.killed = true;
                let (vm, verb) = (self.vm, UnitVerb::Kill);
                more(Effect::Host(CoreRequest::Unit { vm, verb }.into()))
            }
            None if now < self.until => more(Effect::Wait(POLL)),
            None => Progress::Failed(no_answer()),
        }
    }
}

/// How long systemd may take to begin what it was told.
const QUEUED: Millis = Millis(10_000);

/// Waits until the VMM runs its guest. systemd limits how long that may take.
#[derive(Clone, Debug)]
pub struct Up {
    vm: VmId,
    /// Moves on while the unit is activating.
    until: Millis,
    seen_activating: bool,
    /// Since when nothing of the VM has been starting.
    quiet_since: Option<Millis>,
    /// Set once the start has failed and only the reason is missing.
    failed: Option<Option<Incarnation>>,
}

impl Up {
    pub const fn new(vm: VmId) -> Self {
        Self {
            vm,
            until: Millis(0),
            seen_activating: false,
            quiet_since: None,
            failed: None,
        }
    }

    fn start(&mut self, now: Millis) -> Progress {
        self.until = now.saturating_add(PATIENCE);
        ask_for_states()
    }

    fn answered(&mut self, now: Millis, result: HostResult) -> Progress {
        if let Some(incarnation) = self.failed {
            return Progress::Failed(start_failed(incarnation, result));
        }
        let state = state_of(&self.vm, result);
        // The VMM comes last, after its proxy and its network.
        let others_start = state.as_ref().is_some_and(|state| {
            let others = state.iter().flat_map(|state| [state.proxy, state.net]);
            others
                .into_iter()
                .any(|state| state == ActiveState::Activating)
        });
        let state = state.map(|state| {
            state.map_or((ActiveState::Inactive, None), |state| {
                (state.vmm, state.incarnation)
            })
        });
        match state {
            Some((ActiveState::Active, _)) => return Progress::Done(None),
            Some((ActiveState::Activating, _)) => {
                self.seen_activating = true;
                self.until = now.saturating_add(PATIENCE);
            }
            Some((ActiveState::Failed, incarnation)) => {
                self.failed = Some(incarnation);
                return more(Effect::Host(CoreRequest::ExitRecord { vm: self.vm }.into()));
            }
            Some((ActiveState::Inactive, _)) if !others_start => {
                let since = *self.quiet_since.get_or_insert(now);
                // The start may still be in systemd's queue.
                if self.seen_activating || now >= since.saturating_add(QUEUED) {
                    return Progress::Failed(Problem::new(
                        ProblemCode::Conflict,
                        "the VM was stopped while it was starting",
                    ));
                }
            }
            Some((ActiveState::Inactive | ActiveState::Deactivating, _)) => {
                self.quiet_since = None;
            }
            None => {}
        }
        if now < self.until {
            return more(Effect::Wait(POLL));
        }
        Progress::Failed(Problem::new(
            ProblemCode::Timeout,
            "the VM's unit did not start",
        ))
    }
}

fn start_failed(incarnation: Option<Incarnation>, result: HostResult) -> Problem {
    let mut detail = "the VM did not start".to_owned();
    if let Ok(HostReply::Exit(Some(exit))) = result
        && Some(exit.incarnation) == incarnation
    {
        detail += &match (exit.oom, exit.code, exit.signal) {
            (true, _, _) => ": the host ran out of memory".to_owned(),
            (_, Some(code), _) => format!(": the VMM exited with status {code}"),
            (_, _, Some(signal)) => format!(": the VMM was killed by signal {signal}"),
            _ => String::new(),
        };
    }
    Problem::new(ProblemCode::Internal, detail)
}

/// Stops a VM and waits until nothing of it runs.
#[derive(Clone, Debug)]
pub struct Down {
    vm: VmId,
    graceful: Millis,
    asked_at: Millis,
    until: Millis,
    /// Sent and not answered yet.
    request: Option<UnitVerb>,
    killed: bool,
}

impl Down {
    pub const fn new(vm: VmId, graceful: Millis) -> Self {
        Self {
            vm,
            graceful,
            asked_at: Millis(0),
            until: Millis(0),
            request: None,
            killed: false,
        }
    }

    /// Leaves the guest no longer than this from now on. More than it has left changes nothing.
    fn hurry(&mut self, now: Millis, graceful: Millis) -> Option<Effect> {
        let sooner = now.saturating_add(graceful) < self.asked_at.saturating_add(self.graceful);
        if self.killed || !sooner {
            return None;
        }
        self.graceful = graceful;
        match self.start(now) {
            Progress::More(effect) => effect,
            Progress::Done(_) | Progress::Failed(_) => None,
        }
    }

    fn ask(&mut self, verb: UnitVerb) -> Progress {
        self.request = Some(verb);
        let vm = self.vm;
        more(Effect::Host(CoreRequest::Unit { vm, verb }.into()))
    }

    fn start(&mut self, now: Millis) -> Progress {
        self.asked_at = now;
        // roost-vmctl walks the ladder inside the unit, so this only has to outlast it.
        self.until = now
            .saturating_add(self.graceful)
            .saturating_add(QUIT_GRACE)
            .saturating_add(PATIENCE);
        let graceful = self.graceful;
        self.ask(UnitVerb::Stop { graceful })
    }

    fn answered(&mut self, now: Millis, result: HostResult) -> Progress {
        if self.request.is_some() {
            return match result {
                Ok(_) => {
                    self.request = None;
                    ask_for_states()
                }
                // Never started.
                Err(HostRefusal {
                    kind: RefusalKind::Missing,
                    ..
                }) => Progress::Done(None),
                Err(refusal) => Progress::Failed(host_problem(refusal)),
            };
        }
        if is_down(&self.vm, result) {
            return Progress::Done(None);
        }
        if now < self.until {
            return more(Effect::Wait(POLL));
        }
        if self.killed {
            return Progress::Failed(Problem::new(
                ProblemCode::Timeout,
                "the VM's processes cannot be killed",
            ));
        }
        self.killed = true;
        self.until = now.saturating_add(PATIENCE);
        self.ask(UnitVerb::Kill)
    }
}

/// Asks the guest to shut down, once.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    /// roostd ended before it wrote down an answer. The guest may be going down, and nobody knows
    /// whether somebody uses it since.
    pub may_have_asked: bool,
}

impl Ask {
    fn start(&self) -> Progress {
        if self.may_have_asked {
            return Progress::Done(None);
        }
        more(Effect::Vmm(VmmCommand::Agent(
            AgentCommand::ShutdownIfUnused,
        )))
    }

    /// Whoever does not say no may go down, and nobody can stop that.
    fn answered(error: Option<BackendError>) -> Progress {
        match error {
            Some(error) if did_nothing(&error.kind) => {
                let mut problem = vmm_problem(error);
                problem.detail = format!(
                    "nobody seemed to use the VM, but its guest did not shut down: {}",
                    problem.detail
                );
                Progress::Failed(problem)
            }
            _ => Progress::Done(None),
        }
    }
}

/// Whether the guest certainly goes on in spite of a command.
const fn did_nothing(error: &ErrorKind) -> bool {
    matches!(
        error,
        ErrorKind::AgentRefused(_)
            | ErrorKind::Busy { .. }
            | ErrorKind::Conflict { .. }
            | ErrorKind::ControlLost
            | ErrorKind::Refused
            | ErrorKind::Rejected(_)
            | ErrorKind::ResourceExhausted(_)
            | ErrorKind::Unavailable { .. }
            | ErrorKind::Unsupported(_)
    )
}

/// Waits until a guest that was asked to shut down has done so. Its power is for people to cut.
#[derive(Clone, Debug)]
pub struct Leave {
    vm: VmId,
    graceful: Millis,
    until: Millis,
}

impl Leave {
    pub const fn new(vm: VmId, graceful: Millis) -> Self {
        Self {
            vm,
            graceful,
            until: Millis(0),
        }
    }

    fn start(&mut self, now: Millis) -> Progress {
        self.until = now.saturating_add(self.graceful);
        ask_for_states()
    }

    fn answered(&self, now: Millis, result: HostResult) -> Progress {
        if is_down(&self.vm, result) {
            return Progress::Done(None);
        }
        if now < self.until {
            return more(Effect::Wait(POLL));
        }
        Progress::Failed(Problem::new(
            ProblemCode::Timeout,
            "nobody used the VM, so its guest was asked to shut down, and it still runs; `roost vm \
             stop --force` cuts its power",
        ))
    }
}

#[cfg(test)]
mod tests {
    use roost_types::{Generation, UnixMillis};

    use super::*;

    /// When the wait for a VM ends that never gets further than this, and how.
    fn waits_for(vmm: ActiveState, proxy: ActiveState) -> (Millis, Problem) {
        let vm = VmId::new(UnixMillis(0), [0; 10]);
        let unit = UnitState {
            vm,
            vmm,
            proxy,
            net: ActiveState::Inactive,
            generation: Generation(1),
            incarnation: None,
            damage: None,
        };
        let mut up = Up::new(vm);
        up.start(Millis(0));
        let mut now = Millis(0);
        loop {
            match up.answered(now, Ok(HostReply::Units(vec![unit.clone()]))) {
                Progress::More(_) => now = now.saturating_add(POLL),
                Progress::Failed(problem) => return (now, problem),
                Progress::Done(_) => panic!("it does not run"),
            }
        }
    }

    #[test]
    fn a_start_that_was_cut_short_does_not_hold_the_vm_for_long() {
        let (time, problem) = waits_for(ActiveState::Inactive, ActiveState::Inactive);
        assert_eq!((time, problem.code), (QUEUED, ProblemCode::Conflict));
        // The proxy may take its time, and the VMM begins after it.
        let (time, problem) = waits_for(ActiveState::Inactive, ActiveState::Activating);
        assert!(time >= PATIENCE, "{time}");
        assert_eq!(problem.code, ProblemCode::Timeout);
    }
}
