use std::collections::BTreeMap;

use roost_types::{Incarnation, Millis, NodeId, VmId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{NoBody, NoPath, ProjectQuery, declare::ops, payload::json_payload};

ops! {
    target: Vm, runs_on: Local, guests: Never;

    /// Sample local VMs visible to the caller and, with node.read, the host
    TELEMETRY_LIST: "telemetry.list" Get "/v1/telemetry"
        (NoPath, ProjectQuery, NoBody) -> Telemetry
        { requires: VmRead }
}

/// Counters from one node. Unavailable counters are absent or null. Compare only
/// successive samples of the same node and discard differences across resets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Telemetry {
    pub node: NodeId,
    /// From this daemon's monotonic clock.
    pub sampled_at: Millis,
    /// Requires node.read independently of access to the node's VMs.
    pub host: Option<HostUsage>,
    /// Fence rate calculations across VM restarts between inventory updates.
    #[serde(default)]
    pub runs: BTreeMap<VmId, Incarnation>,
    pub vms: BTreeMap<VmId, VmUsage>,
}

json_payload!(Telemetry);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct HostUsage {
    /// Cumulative busy ticks across CPUs, in the same units as cpuTotal.
    pub cpu_busy: Option<u64>,
    pub cpu_total: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
}

/// Resource charges on the host. Memory includes VMM overhead.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct VmUsage {
    pub cpu_usec: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
}
