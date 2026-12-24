//! Values that are the same in every run.

use std::collections::BTreeSet;

use berth_types::{GiB, MiB, Name, NodeId, UnixMillis, VmId};
use proptest::prelude::*;

use crate::{
    Ceilings, Creator, GUEST_GRANTABLE, NodeCeiling, OwnerChain, OwnerLink, Signer as _,
    SoftwareKey, Subject,
};

pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}

pub fn name(text: &str) -> Name {
    text.parse().unwrap()
}

pub fn vm(n: u8) -> VmId {
    VmId::new(UnixMillis(u64::from(n)), [n; 10])
}

pub fn node(n: u8) -> NodeId {
    NodeId::from_digest(&key(n).public().digest())
}

/// A VM that its parent created under the grant `agents`.
pub fn link(of: u8, on: u8) -> OwnerLink {
    OwnerLink {
        vm: vm(of),
        node: node(on),
        grant: Some(name("agents")),
        privileges: GUEST_GRANTABLE.iter().copied().collect(),
    }
}

/// A chain of `(vm, node)`, the root VM first.
pub fn chain(links: &[(u8, u8)]) -> OwnerChain {
    let root = Creator::Subject(Subject::User(name("alice")));
    let (first, rest) = links.split_first().unwrap();
    let chain = OwnerChain::new(root, vm(first.0), node(first.1));
    rest.iter()
        .fold(chain, |chain, at| chain.child(link(at.0, at.1)).unwrap())
}

fn names() -> impl Strategy<Value = BTreeSet<Name>> {
    prop::sample::subsequence(vec!["a", "b", "c"], 0..=3)
        .prop_map(|names| names.into_iter().map(name).collect())
}

fn node_ceiling() -> impl Strategy<Value = NodeCeiling> {
    prop_oneof![
        Just(NodeCeiling::Host),
        Just(NodeCeiling::Any),
        names().prop_map(NodeCeiling::Named),
    ]
}

/// Small values, so that equal and nested ceilings are common.
pub fn ceilings() -> impl Strategy<Value = Ceilings> {
    let sizes = (
        0..3u32,
        0..3u32,
        0..3u64,
        0..3u64,
        0..3u16,
        0..3u64,
        0..3u64,
        0..3u64,
    );
    let sets = (names(), names(), names(), node_ceiling());
    (sizes, sets, any::<bool>(), 0..3u16, 0..3u8).prop_map(
        |(sizes, (images, networks, storage, nodes), persistent, host_forwards, max_depth)| {
            Ceilings {
                max_vms: sizes.0,
                total_vcpus: sizes.1,
                total_memory: MiB(sizes.2),
                total_disk: GiB(sizes.3),
                vm_vcpus: sizes.4,
                vm_memory: MiB(sizes.5),
                vm_disk: GiB(sizes.6),
                max_ttl_seconds: sizes.7,
                persistent,
                images,
                networks: networks
                    .iter()
                    .map(|name| name.as_str().parse().unwrap())
                    .collect(),
                storage,
                host_forwards,
                nodes,
                max_depth,
            }
        },
    )
}
