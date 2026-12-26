use berth_auth::{Ceilings, Demand, Lease, Signed, Usage, WorkloadId};
use berth_fleet_core::{NodeAdvert, Reservation, VmRecord};
use berth_types::{Bytes64, Name, ReservationId, UniqueName, UnixMillis, VmId, VmRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{lenient, payload::json_payload};

/// What a guest may know about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SelfInfo {
    pub identity: WorkloadId,
    pub name: Name,
    pub expires_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SelfMetadata {
    pub id: VmId,
    pub name: Name,
    pub hostname: Option<String>,
    pub ssh_authorized_keys: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub grants: Vec<GrantQuota>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantQuota {
    pub grant: Name,
    #[serde(deserialize_with = "lenient::spec")]
    pub ceilings: Ceilings,
    pub usage: Usage,
    pub expires_at: Option<UnixMillis>,
}

/// From the node that hosts a guest to the home node, which keeps the only ledger of grants. The
/// signed request names the guest, so the body does not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseRequest {
    /// Chosen by the sender. The same request again gets the same lease.
    pub request: Bytes64,
    /// May be left out by a guest that has one grant.
    #[serde(default)]
    pub grant: Option<Name>,
    pub demand: Demand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeaseReply {
    pub lease: Signed<Lease>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UnleaseRequest {
    pub child: VmId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitRequest {
    pub reservation: Signed<Reservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseRequest {
    pub reservation: ReservationId,
    pub vm: VmId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutcomeRequest {
    pub vm: VmId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdvertReply {
    pub advert: Signed<NodeAdvert>,
}

/// Asks a node which VMs it holds under this id, or under this name in the project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocateRequest {
    pub vm: VmRef,
    pub project: Name,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocateReply {
    pub records: Vec<Signed<VmRecord>>,
}

/// The home node asks what is in a project before it deletes that.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AskProject {
    /// A later one of the same name is not meant.
    pub project: UniqueName,
    /// When the project was made, by which a node that is behind knows an earlier one.
    pub created_at: UnixMillis,
    /// When the home node began to delete the project. What it said before that, but arrives later,
    /// changes nothing.
    pub asked_at: UnixMillis,
    pub step: ProjectStep,
}

/// What a node does with a project besides saying what it has there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProjectStep {
    Look,
    /// A node that has nothing in the project takes nothing new for it until it hears what became of
    /// the deletion.
    Close,
    /// Takes that back.
    Open,
}

/// What a node has in a project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectContents {
    pub vms: u64,
    pub volumes: u64,
}

/// Tells the home node where a child landed. The child can act only from there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettleRequest {
    pub record: Signed<VmRecord>,
    /// What the child was created with, because the record does not say what the child needs. A home
    /// node that took over learns from it what an earlier one gave out.
    #[serde(default)]
    pub lease: Option<Signed<Lease>>,
}

json_payload!(
    AdvertReply,
    AskProject,
    CommitRequest,
    LeaseReply,
    LeaseRequest,
    LocateReply,
    LocateRequest,
    OutcomeRequest,
    ProjectContents,
    Quota,
    ReleaseRequest,
    SelfInfo,
    SelfMetadata,
    SettleRequest,
    UnleaseRequest,
);

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use berth_auth::{Creator, OwnerChain, Signer as _, SoftwareKey};
    use berth_types::{
        Blake3, Epoch, FleetId, GiB, LeaseId, MiB, NodeId, ObjectId, Reach, UniqueName, UnixMillis,
    };

    use super::*;

    const NOW: UnixMillis = UnixMillis(1_000);

    fn settle(with_lease: bool) -> SettleRequest {
        let key = SoftwareKey::from_secret(&[1; 32]).unwrap();
        let node = NodeId::from_digest(&key.public().digest());
        let (parent, child) = (VmId::new(NOW, [1; 10]), VmId::new(NOW, [2; 10]));
        let project = UniqueName {
            name: "lab".parse().unwrap(),
            id: ObjectId::new([5; 16]),
        };
        let chain = OwnerChain::new(Creator::LocalAdmin { node, uid: 0 }, parent, node);
        let fleet = FleetId::new([1; 16]);
        let lease = Lease {
            fleet,
            id: LeaseId::new(NOW, [3; 10]),
            grant: UniqueName {
                name: "agents".parse().unwrap(),
                id: ObjectId::new([4; 16]),
            },
            child,
            chain,
            project: project.clone(),
            privileges: BTreeSet::new(),
            demand: Demand {
                vcpus: 1,
                memory: MiB(512),
                disk: GiB(4),
                ttl_seconds: Some(600),
                images: BTreeMap::new(),
                networks: BTreeSet::new(),
                storage: BTreeSet::new(),
                host_forwards: 0,
                exposes: false,
                nested: false,
                reach: Reach::Internet,
                cpu_weight: 100,
                nodes: vec![node],
                delegate: None,
            },
            nodes: vec![node],
            not_after: UnixMillis(2_000),
        };
        let record = VmRecord {
            fleet,
            vm: child,
            node,
            epoch: Epoch(0),
            name: "worker".parse().unwrap(),
            project,
            spec_hash: Blake3::of(b"spec"),
            chain: lease.child_chain(node).unwrap(),
            reservation: ReservationId::new(NOW, [4; 10]),
            at: NOW,
            hand_overs: Vec::new(),
        };
        SettleRequest {
            record: Signed::sign(&record, &key).unwrap(),
            lease: with_lease.then(|| Signed::sign(&lease, &key).unwrap()),
        }
    }

    #[test]
    fn a_settled_child_may_come_with_its_lease() {
        for with_lease in [false, true] {
            let request = settle(with_lease);
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(
                serde_json::from_str::<SettleRequest>(&json).unwrap(),
                request
            );
        }
    }

    #[test]
    fn a_node_of_an_older_release_settles_without_a_lease() {
        let request = settle(false);
        let mut json = serde_json::to_value(&request).unwrap();
        json.as_object_mut().unwrap().remove("lease").unwrap();
        assert_eq!(
            serde_json::from_value::<SettleRequest>(json).unwrap(),
            request
        );
    }
}
