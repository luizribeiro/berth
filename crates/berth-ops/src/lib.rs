//! Every effect is written to the journal before and after it runs, so an operation survives a
//! crash at any point. berth-vmctl runs the same stop ladder without berthd.
#![allow(clippy::todo)]

mod saga;
mod sagas;
mod stop;

pub use berth_api::OpKind;
pub use saga::{Effect, Saga, SagaIn, StepRecord, StepState};
pub use sagas::{CloneSaga, CreateSaga, DeleteSaga, ReconfigureSaga, StartSaga, VmTarget};
pub use stop::{QUIT_GRACE, StopLadder, StopRung};
