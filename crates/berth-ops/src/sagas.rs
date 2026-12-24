use berth_api::OpKind;
use berth_privd_proto::{RenderedLaunch, VolumeOp};
use berth_spec::ImageRef;
use berth_types::{Millis, VmId, VolumeId};

use crate::{Effect, Saga, SagaIn, StepRecord};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmTarget {
    pub vm: VmId,
    /// Whether the VMM is running when the operation begins.
    pub running: bool,
}

macro_rules! sagas {
    ($($(#[$doc:meta])* $name:ident($kind:ident) { $($field:ident: $type:ty),* $(,)? })*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Debug)]
            pub struct $name {
                journal: Vec<StepRecord>,
                $($field: $type,)*
            }

            impl $name {
                pub fn new($($field: $type),*) -> Self {
                    Self::resume(&[], $($field),*)
                }

                /// Continues or rolls back what the journal shows was in flight.
                pub fn resume(journal: &[StepRecord], $($field: $type),*) -> Self {
                    Self { journal: journal.to_vec(), $($field,)* }
                }
            }

            impl Saga for $name {
                fn kind(&self) -> OpKind {
                    OpKind::$kind
                }

                fn step(&mut self, _now: Millis, _input: SagaIn) -> Vec<Effect> {
                    let _ = (&self.journal, $(&self.$field),*);
                    todo!()
                }
            }
        )*
    };
}

sagas! {
    /// Images, volumes, generation 1, start. A failure removes everything it made.
    CreateSaga(Create) {
        vm: VmId,
        images: Vec<ImageRef>,
        volumes: Vec<VolumeOp>,
        launch: Box<RenderedLaunch>,
        autostart: bool,
        start: bool,
    }
    StartSaga(Start) {
        vm: VmId,
        launch: Option<Box<RenderedLaunch>>,
        autostart: bool,
    }
    DeleteSaga(Delete) {
        target: VmTarget,
        graceful: Option<Millis>,
        volumes: Vec<VolumeId>,
    }
    /// Copies the volumes of a stopped VM. The copy's identity comes with its launch.
    CloneSaga(Clone) {
        vm: VmId,
        volumes: Vec<VolumeOp>,
        launch: Box<RenderedLaunch>,
    }
    /// Writes the next generation. A running VM uses it from its next start.
    ReconfigureSaga(Reconfigure) {
        target: VmTarget,
        launch: Box<RenderedLaunch>,
        autostart: bool,
    }
}
