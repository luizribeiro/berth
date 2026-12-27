use std::{io, process::Command};

use crate::{SetupError, WorkerInput, WorkerLimits};

pub(super) fn configure_launch(_command: &mut Command) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn validate(_limits: WorkerLimits) -> Result<(), SetupError> {
    Err(SetupError::Unsupported)
}

#[allow(unsafe_code)]
pub(super) unsafe fn enter(
    _limits: WorkerLimits,
    _managed: bool,
) -> Result<WorkerInput, SetupError> {
    Err(SetupError::Unsupported)
}
