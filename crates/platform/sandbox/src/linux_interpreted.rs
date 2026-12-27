use std::{io, process::Command};

use crate::{SetupError, WorkerInput, WorkerLimits, interpreted::InterpretedLimits};

fn limits(policy: InterpretedLimits) -> WorkerLimits {
    WorkerLimits {
        cpu_seconds: policy.cpu_seconds.get(),
        memory: policy.native_memory,
    }
}

pub(super) fn configure_launch(command: &mut Command) -> io::Result<()> {
    crate::platform::configure_launch(command)
}

pub(super) fn validate(policy: InterpretedLimits) -> Result<(), SetupError> {
    limits(policy).validate()
}

#[allow(unsafe_code)]
pub(super) unsafe fn enter(policy: InterpretedLimits) -> Result<WorkerInput, SetupError> {
    // SAFETY: the interpreted entry point has the same managed bootstrap contract.
    unsafe { crate::platform::enter(limits(policy), true) }
}
