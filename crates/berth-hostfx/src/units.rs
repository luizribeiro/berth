use std::path::PathBuf;

use berth_privd_proto::{ActiveState, HostMode};
use berth_types::VmId;

use crate::{Bundle, HostError, Paths};

/// The template units that make up one VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnitKind {
    Vmm,
    Proxy,
    Net,
}

impl UnitKind {
    pub fn name(self, _paths: &Paths, _vm: &VmId) -> String {
        todo!()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawUnit {
    pub name: String,
    pub active: ActiveState,
    pub invocation: String,
}

pub trait UnitManager: Send + Sync {
    fn start(&self, unit: &str) -> Result<(), HostError>;
    fn stop(&self, unit: &str) -> Result<(), HostError>;
    fn kill(&self, unit: &str) -> Result<(), HostError>;
    fn reset_failed(&self, unit: &str) -> Result<(), HostError>;
    fn enable(&self, unit: &str, enabled: bool) -> Result<(), HostError>;
    fn states(&self, pattern: &str) -> Result<Vec<RawUnit>, HostError>;
    fn reload(&self) -> Result<(), HostError>;
}

/// Runs `systemctl` with fixed arguments and never through a shell.
#[derive(Clone, Debug)]
pub struct Systemctl {
    pub user: bool,
    pub bin: PathBuf,
}

impl UnitManager for Systemctl {
    fn start(&self, _unit: &str) -> Result<(), HostError> {
        todo!()
    }

    fn stop(&self, _unit: &str) -> Result<(), HostError> {
        todo!()
    }

    fn kill(&self, _unit: &str) -> Result<(), HostError> {
        todo!()
    }

    fn reset_failed(&self, _unit: &str) -> Result<(), HostError> {
        todo!()
    }

    fn enable(&self, _unit: &str, _enabled: bool) -> Result<(), HostError> {
        todo!()
    }

    fn states(&self, _pattern: &str) -> Result<Vec<RawUnit>, HostError> {
        todo!()
    }

    fn reload(&self) -> Result<(), HostError> {
        todo!()
    }
}

/// File name and content of every unit. The only source of unit text.
pub fn render_units(_paths: &Paths, _bundle: &Bundle, _mode: HostMode) -> Vec<(String, String)> {
    todo!()
}
