use berth_privd_proto::{HostRequest, HostResult};

use crate::{Bundle, Paths, UnitManager};

/// Carries out requests one at a time.
pub struct Executor<U: UnitManager> {
    paths: Paths,
    bundle: Bundle,
    units: U,
}

impl<U: UnitManager> Executor<U> {
    pub fn new(paths: Paths, bundle: Bundle, units: U) -> Self {
        Self {
            paths,
            bundle,
            units,
        }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    pub fn units(&self) -> &U {
        &self.units
    }

    pub fn handle(&self, _request: HostRequest) -> HostResult {
        todo!()
    }
}
