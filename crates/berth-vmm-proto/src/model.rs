//! The reference model: which replies and events are legal in which state. It returns a set of
//! outcomes because real VMMs race with their guests.

use std::collections::{BTreeMap, BTreeSet};

use berth_caps::{CapReport, Relaxation};
use berth_types::Epoch;

use crate::{Ack, BackendError, CmdId, RunState, VmmCommand, VmmEvent};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub run: RunState,
    pub busy: Option<CmdId>,
    /// Replies already given, because a repeated command id must get the same one.
    pub replies: BTreeMap<CmdId, Result<Ack, BackendError>>,
    pub exited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Cmd(CmdId, VmmCommand),
    Guest(GuestAction),
    Fault(FaultClass),
    Reconnect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestAction {
    Poweroff,
    Reboot,
    Panic,
    Hang,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultClass {
    KillVmm,
    ControlDrop,
    KillController,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Reply(CmdId, Result<Ack, BackendError>),
    Event(VmmEvent),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    #[error("no legal state explains {observation:?}")]
    Rejected {
        observation: Box<Observation>,
        candidates: Vec<ModelState>,
    },
    #[error("expected before the deadline: {expected}")]
    Undischarged { expected: String },
    /// Never counts as a pass.
    #[error("inconclusive: {why}")]
    Inconclusive { why: &'static str },
}

/// Follows every state the VMM could be in, given what was sent and seen.
#[derive(Clone, Debug)]
pub struct Checker {
    report: CapReport,
    candidates: Vec<ModelState>,
}

impl Checker {
    pub const MAX_CANDIDATES: usize = 16;

    pub fn new(report: &CapReport) -> Self {
        Self {
            report: report.clone(),
            candidates: vec![ModelState {
                run: RunState::Created,
                busy: None,
                replies: BTreeMap::new(),
                exited: false,
            }],
        }
    }

    pub fn relaxations(&self) -> &BTreeSet<Relaxation> {
        &self.report.relaxations
    }

    pub fn candidates(&self) -> &[ModelState] {
        &self.candidates
    }

    pub fn input(&mut self, _input: &Input) {
        todo!()
    }

    pub fn observe(&mut self, _observation: &Observation) -> Result<(), Violation> {
        todo!()
    }

    /// Fails when something that had to happen has not.
    pub fn settle(&self) -> Result<(), Violation> {
        todo!()
    }
}

/// Checks a recorded stream: rising sequence numbers, `Observed` first, one exit per instance.
pub fn validate(_log: &[(Epoch, u64, VmmEvent)]) -> Result<(), Violation> {
    todo!()
}
