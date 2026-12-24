//! Values that are the same in every run.

use berth_types::{Name, NodeId, UnixMillis, VmId};

use crate::{Creator, GUEST_GRANTABLE, OwnerChain, OwnerLink, Signer as _, SoftwareKey, Subject};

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
