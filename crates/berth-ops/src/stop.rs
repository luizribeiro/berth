use berth_api::OpKind;
use berth_types::{Millis, VmId};

use crate::{Effect, Saga, SagaIn};

pub const QUIT_GRACE: Millis = Millis(5_000);

/// The rungs in order. Pulling the power is always the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StopRung {
    Agent,
    Acpi,
    /// Some guests ignore the first press.
    AcpiAgain,
    Waiting,
    Quit,
    Kill,
}

#[derive(Clone, Debug)]
pub struct StopLadder {
    vm: VmId,
    graceful: Millis,
    rung: StopRung,
}

impl StopLadder {
    pub fn graceful(vm: VmId, graceful: Millis) -> Self {
        Self {
            vm,
            graceful,
            rung: StopRung::Agent,
        }
    }

    pub fn forced(vm: VmId) -> Self {
        Self {
            vm,
            graceful: Millis(0),
            rung: StopRung::Quit,
        }
    }

    pub fn rung(&self) -> StopRung {
        self.rung
    }
}

impl Saga for StopLadder {
    fn kind(&self) -> OpKind {
        OpKind::Stop
    }

    fn step(&mut self, _now: Millis, _input: SagaIn) -> Vec<Effect> {
        let _ = (self.vm, self.graceful);
        todo!()
    }
}
