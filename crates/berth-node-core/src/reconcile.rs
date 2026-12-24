use berth_api::OwnerInfo;
use berth_privd_proto::UnitState;
use berth_spec::{GuestIdentity, VmSpec};
use berth_types::{Generation, Labels, Millis, Name, UnixMillis, VmId, VolumeId};
use serde::{Deserialize, Serialize};

/// What the node stores about a VM. The node is the only owner of this record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VmRecord {
    pub id: VmId,
    pub name: Name,
    pub project: Name,
    pub labels: Labels,
    pub spec: VmSpec,
    pub generation: Generation,
    /// The generation that was written for the launcher last.
    pub applied: Generation,
    pub identity: GuestIdentity,
    pub volumes: Vec<VolumeId>,
    pub managed_by: Option<Name>,
    pub owner: Option<OwnerInfo>,
    /// False after a stop that a user asked for.
    pub want_running: bool,
    pub created_at: UnixMillis,
    pub expires_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Take over a running VM without touching it.
    Adopt(VmId),
    Start(VmId),
    /// The VM outlived its time to live.
    Reap(VmId),
    ResetFailed(VmId),
    /// A unit without a record. Reported and never touched.
    ReportOrphan(VmId),
}

pub fn plan_reconcile(
    _desired: &[VmRecord],
    _units: &[UnitState],
    _now: UnixMillis,
    _since_boot: Millis,
) -> Vec<ReconcileAction> {
    todo!()
}
