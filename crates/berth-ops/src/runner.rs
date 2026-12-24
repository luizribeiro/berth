use berth_api::{Problem, ProblemCode};
use berth_privd_proto::{CoreRequest, HostRequest, VolumeOp};
use berth_types::{Autostart, Millis, VmId};

use crate::{
    Effect, OwnVolume, Rendered, SagaIn, StepRecord, StepState,
    task::{Calls, Progress, Task},
};

#[derive(Clone, Debug)]
pub struct Step {
    pub name: &'static str,
    pub action: Action,
    /// Must succeed even if the step did nothing. Empty when there is nothing to undo.
    pub undo: Vec<HostRequest>,
    pub on_failure: OnFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnFailure {
    UndoAll,
    /// The earlier steps are good, whatever comes of this one.
    UndoThis,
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
pub struct Runner {
    steps: Vec<Step>,
    /// How many steps ever began, in this process or before a crash. A resumed operation starts
    /// over at times, and then a step fails while later ones have something to undo.
    begun: usize,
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

impl Runner {
    pub fn resume(steps: Vec<Step>, journal: &[StepRecord]) -> Self {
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
        let failure = journal.iter().find_map(|record| match &record.state {
            StepState::Failed(problem) => {
                let failed = steps.iter().position(|step| step.name == record.step)?;
                Some((failed, problem.clone()))
            }
            _ => None,
        });
        let start = if let Some((failed, problem)) = failure {
            let mut pending = to_undo(&steps, failed, begun);
            pending.retain(|&step| state(&steps[step]) != Some(&StepState::RolledBack));
            Start::Undo(Failure { problem, pending })
        } else {
            let unfinished = |step: &Step| state(step) != Some(&StepState::Done);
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
                self.phase = Phase::Leaving(step);
                Some(self.journal(step, StepState::Done))
            }
            Progress::Failed(problem) => Some(self.fail(step, problem)),
        }
    }

    fn fail(&mut self, step: usize, problem: Problem) -> Effect {
        self.phase = Phase::Failing(Failure {
            problem: problem.clone(),
            pending: to_undo(&self.steps, step, self.begun),
        });
        self.journal(step, StepState::Failed(problem))
    }

    fn undo(&mut self, now: Millis, mut failure: Failure) -> Option<Effect> {
        let Some(step) = failure.pending.pop() else {
            return Some(Effect::Finish(Err(failure.problem)));
        };
        let mut task = Task::Calls(Calls::new(self.steps[step].undo.iter().cloned()));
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

fn to_undo(steps: &[Step], failed: usize, begun: usize) -> Vec<usize> {
    let range = match steps[failed].on_failure {
        OnFailure::UndoAll => 0..begun,
        OnFailure::UndoThis => failed..failed + 1,
    };
    range.filter(|&step| !steps[step].undo.is_empty()).collect()
}
