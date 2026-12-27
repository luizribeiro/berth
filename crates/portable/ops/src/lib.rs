//! Long-running operations as state machines. Every step is written to the journal before and after
//! it runs, so an operation survives a crash at any point. berth-vmctl runs the same stop ladder
//! without berthd.

mod runner;
mod saga;
mod stop;
mod task;
#[cfg(test)]
mod tests;
mod vm;

pub use berth_api::OpKind;
pub use runner::may_have_worked;
pub use saga::{
    Effect, Errand, Rendered, Saga, SagaIn, StepRecord, StepState, host_problem, vmm_problem,
};
pub use stop::{QUIT_GRACE, StopLadder, StopRung};
pub use vm::{Define, OwnVolume, Pause, SnapshotCopy, VmOp, VmSaga};
