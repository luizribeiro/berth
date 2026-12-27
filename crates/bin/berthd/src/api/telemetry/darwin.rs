use berth_api::{HostUsage, VmUsage};
use berth_hostfx::Paths;
use berth_types::VmId;
use std::collections::BTreeMap;

pub(super) fn sample(_paths: &Paths, _ids: &[VmId]) -> (HostUsage, BTreeMap<VmId, VmUsage>) {
    Default::default()
}
