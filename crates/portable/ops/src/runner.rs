use roost_api::{Problem, ProblemCode};
use roost_privd_proto::{CoreRequest, HostRequest, VolumeOp};
use roost_types::{Autostart, Millis, VmId};

use crate::{
    Effect, OwnVolume, Rendered, SagaIn, StepRecord, StepState, VmOp,
    task::{Calls, Progress, Task},
};

#[derive(Clone, Debug)]
pub struct Step {
    pub name: &'static str,
    pub action: Action,
    /// Must succeed even if the step did nothing.
    pub undo: Option<Task>,
    pub on_failure: OnFailure,
    /// The host may use what the earlier steps made as soon as this one had its effect, so they are
    /// not undone after that.
    pub commits: bool,
    /// Whether this one is undone even then.
    pub undone_late: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnFailure {
    UndoAll,
    /// The earlier steps are good, whatever comes of this one.
    UndoThis,
    /// It is tried again some other time, and the later steps must not wait for that.
    GoOn,
}

#[derive(Clone, Debug)]
pub enum Action {
    Run(Task),
    /// Makes the volumes that [`Task::Prepare`] asked for.
    Volumes {
        vm: VmId,
        own: Vec<OwnVolume>,
    },
    /// Applies the launch file that [`Task::Prepare`] asked for.
    Apply {
        autostart: Option<Autostart>,
    },
}

impl Action {
    fn needs_rendered(&self) -> bool {
        !matches!(self, Self::Run(_))
    }

    fn task(&self, rendered: Option<&Rendered>) -> Result<Task, Problem> {
        let requests = match (self, rendered) {
            (Self::Run(task), _) => return Ok(task.clone()),
            (_, None) => return Err(bug("a step came before what it depends on")),
            (Self::Volumes { vm, own }, Some(rendered)) => volumes(*vm, own, &rendered.volumes)?,
            (Self::Apply { autostart }, Some(rendered)) => {
                vec![apply(rendered, *autostart)]
            }
        };
        Ok(Task::Calls(Calls::new(requests)))
    }
}

fn apply(rendered: &Rendered, autostart: Option<Autostart>) -> HostRequest {
    let launch = rendered.launch.clone();
    CoreRequest::Apply { launch, autostart }.into()
}

/// A volume that is not in the operation would outlive its rollback.
fn volumes(vm: VmId, own: &[OwnVolume], ops: &[VolumeOp]) -> Result<Vec<HostRequest>, Problem> {
    let expected = ops.iter().all(|op| match op {
        // These are about a volume that the VM may have already, and there is nothing to undo: a disk
        // that is larger than its VM says does no harm.
        VolumeOp::WriteSeed { .. } | VolumeOp::Grow { .. } => true,
        VolumeOp::Attach { id, .. } => own.iter().any(|own| own.id == *id && own.keep),
        op => op
            .creates()
            .is_some_and(|id| own.iter().any(|own| own.id == id && !own.keep)),
    });
    if !expected {
        return Err(bug("a volume is not part of the operation"));
    }
    let account = CoreRequest::AllocateUid { vm }.into();
    Ok(std::iter::once(account)
        .chain(ops.iter().cloned().map(Into::into))
        .collect())
}

fn bug(what: &str) -> Problem {
    Problem::new(ProblemCode::Internal, what)
}

/// Runs steps in order, and undoes them in reverse when one fails.
#[derive(Clone, Debug)]
pub struct VmSaga {
    steps: Vec<Step>,
    /// How many steps ever began, in this process or before a crash. A resumed operation starts
    /// over at times, and then a step fails while later ones have something to undo.
    begun: usize,
    /// Up to here the steps can no longer be undone.
    committed: usize,
    rendered: Option<Rendered>,
    phase: Phase,
}

#[derive(Clone, Debug)]
enum Phase {
    /// Nothing happened yet in this process.
    Idle(Start),
    /// The journal holds the step's intent once it answers.
    Entering(usize),
    Working(usize, Task),
    Leaving(usize),
    Failing(Failure),
    Undoing(Failure, usize, Task),
    Undone(Failure),
    Finished,
}

#[derive(Clone, Debug)]
enum Start {
    Run(usize),
    Undo(Failure),
}

#[derive(Clone, Debug)]
struct Failure {
    problem: Problem,
    /// Steps with something left to undo, the next one last.
    pending: Vec<usize>,
}

impl VmSaga {
    pub fn resume(op: &VmOp, journal: &[StepRecord]) -> Self {
        let mut steps = op.steps();
        for step in &mut steps {
            if let Action::Run(Task::Ask(ask)) = &mut step.action {
                ask.may_have_asked = may_have_worked(step.name, journal);
            }
        }
        let state = |step: &Step| {
            let mut latest = journal.iter().rev();
            latest
                .find(|record| record.step == step.name)
                .map(|record| &record.state)
        };
        let begun = steps
            .iter()
            .rposition(|step| state(step).is_some())
            .map_or(0, |last| last + 1);
        let committed = steps
            .iter()
            .position(|step| step.commits && may_have_worked(step.name, journal))
            .map_or(0, |step| step + 1);
        let failure = journal.iter().find_map(|record| match &record.state {
            StepState::Failed(problem) => {
                let failed = steps.iter().position(|step| step.name == record.step)?;
                let ends = steps[failed].on_failure != OnFailure::GoOn;
                ends.then(|| (failed, problem.clone()))
            }
            _ => None,
        });
        let start = if let Some((failed, problem)) = failure {
            let mut pending = to_undo(&steps, failed, committed, begun);
            pending.retain(|&step| state(&steps[step]) != Some(&StepState::RolledBack));
            Start::Undo(Failure { problem, pending })
        } else {
            let unfinished = |step: &Step| match state(step) {
                Some(StepState::Done) => false,
                Some(StepState::Failed(_)) => step.on_failure != OnFailure::GoOn,
                _ => true,
            };
            let next = steps.iter().position(unfinished).unwrap_or(steps.len());
            // What was rendered is not in the journal, so it has to be found out again.
            let from_scratch = steps[next..]
                .iter()
                .any(|step| step.action.needs_rendered());
            Start::Run(if from_scratch { 0 } else { next })
        };
        Self {
            steps,
            begun,
            committed,
            rendered: None,
            phase: Phase::Idle(start),
        }
    }

    pub fn step(&mut self, now: Millis, input: SagaIn) -> Option<Effect> {
        match (std::mem::replace(&mut self.phase, Phase::Finished), input) {
            (Phase::Idle(Start::Run(step)), SagaIn::Begin) => Some(self.enter(step)),
            (Phase::Idle(Start::Undo(failure)), SagaIn::Begin) => self.undo(now, failure),
            (Phase::Entering(step), SagaIn::Journaled) => {
                match self.steps[step].action.task(self.rendered.as_ref()) {
                    Ok(mut task) => {
                        let progress = task.start(now);
                        self.worked(step, task, progress)
                    }
                    Err(problem) => Some(self.fail(step, problem)),
                }
            }
            (Phase::Working(step, mut task), input) => {
                let progress = task.feed(now, input);
                self.worked(step, task, progress)
            }
            (Phase::Leaving(step), SagaIn::Journaled) => Some(self.enter(step + 1)),
            (Phase::Failing(failure) | Phase::Undone(failure), SagaIn::Journaled) => {
                self.undo(now, failure)
            }
            (Phase::Undoing(failure, step, mut task), input) => {
                let progress = task.feed(now, input);
                self.undid(failure, step, task, progress)
            }
            // Not an answer to the effect in flight.
            (phase, _) => {
                self.phase = phase;
                None
            }
        }
    }

    /// Whether nothing happened yet but that the guest was asked to shut down.
    pub fn is_stopping(&self) -> bool {
        matches!(
            &self.phase,
            Phase::Working(_, Task::Down(_) | Task::Leave(_))
        )
    }

    pub fn hurry(&mut self, now: Millis, graceful: Millis) -> Option<Effect> {
        match &mut self.phase {
            Phase::Working(_, task) => task.hurry(now, graceful),
            _ => None,
        }
    }

    fn journal(&self, step: usize, state: StepState) -> Effect {
        let step = self.steps[step].name.to_owned();
        Effect::Journal(StepRecord { step, state })
    }

    fn enter(&mut self, step: usize) -> Effect {
        if step == self.steps.len() {
            return Effect::Finish(Ok(()));
        }
        self.begun = self.begun.max(step + 1);
        self.phase = Phase::Entering(step);
        self.journal(step, StepState::Intent)
    }

    fn worked(&mut self, step: usize, task: Task, progress: Progress) -> Option<Effect> {
        match progress {
            Progress::More(effect) => {
                self.phase = Phase::Working(step, task);
                effect
            }
            Progress::Done(rendered) => {
                self.rendered = rendered.or(self.rendered.take());
                if self.steps[step].commits {
                    self.committed = step + 1;
                }
                self.phase = Phase::Leaving(step);
                Some(self.journal(step, StepState::Done))
            }
            Progress::Failed(problem) if self.steps[step].on_failure == OnFailure::GoOn => {
                self.phase = Phase::Leaving(step);
                Some(self.journal(step, StepState::Failed(problem)))
            }
            Progress::Failed(problem) => Some(self.fail(step, problem)),
        }
    }

    fn fail(&mut self, step: usize, problem: Problem) -> Effect {
        self.phase = Phase::Failing(Failure {
            problem: problem.clone(),
            pending: to_undo(&self.steps, step, self.committed, self.begun),
        });
        self.journal(step, StepState::Failed(problem))
    }

    fn undo(&mut self, now: Millis, mut failure: Failure) -> Option<Effect> {
        let Some(step) = failure.pending.pop() else {
            return Some(Effect::Finish(Err(failure.problem)));
        };
        let Some(mut task) = self.steps[step].undo.clone() else {
            return self.undo(now, failure);
        };
        let progress = task.start(now);
        self.undid(failure, step, task, progress)
    }

    fn undid(
        &mut self,
        mut failure: Failure,
        step: usize,
        task: Task,
        progress: Progress,
    ) -> Option<Effect> {
        match progress {
            Progress::More(effect) => {
                self.phase = Phase::Undoing(failure, step, task);
                effect
            }
            Progress::Done(_) => {
                self.phase = Phase::Undone(failure);
                Some(self.journal(step, StepState::RolledBack))
            }
            // Deleting the VM tries again. What the user must see is why it all began.
            Progress::Failed(problem) => {
                failure.problem.detail += &format!(". Cleaning up failed too: {}", problem.detail);
                Some(Effect::Finish(Err(failure.problem)))
            }
        }
    }
}

fn to_undo(steps: &[Step], failed: usize, committed: usize, begun: usize) -> Vec<usize> {
    let wanted = |step: usize| match steps[failed].on_failure {
        OnFailure::UndoAll => true,
        OnFailure::UndoThis | OnFailure::GoOn => step == failed,
    };
    let undoable = |step: usize| step >= committed || steps[step].undone_late;
    (0..begun)
        .filter(|&step| undoable(step) && wanted(step) && steps[step].undo.is_some())
        .collect()
}

/// Whether a step may have changed the host. A refusal says that it did not, but a crash before the
/// answer leaves that open.
pub fn may_have_worked(step: &str, journal: &[StepRecord]) -> bool {
    let mut open = false;
    for record in journal.iter().filter(|record| record.step == step) {
        match record.state {
            StepState::Done => return true,
            StepState::Intent if open => return true,
            StepState::Intent => open = true,
            StepState::Failed(_) | StepState::RolledBack => open = false,
        }
    }
    open
}
