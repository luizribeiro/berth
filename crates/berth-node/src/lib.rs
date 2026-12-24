//! Owns the records of the VMs that run here. VMMs are systemd units, so they outlive this process.

mod admission;
mod vms;

use std::sync::Arc;

use berth_auth::SystemAuthority;
use berth_service::{Admission, Deps, VmService};

pub struct NodeServices {
    pub vms: Arc<dyn VmService>,
    pub admission: Arc<dyn Admission>,
}

/// `authority` lets the node act on its own: it ends VMs whose time is up, and restarts others.
pub fn new(deps: Deps, authority: SystemAuthority) -> NodeServices {
    let node = Arc::new(Node {
        _deps: deps,
        _authority: authority,
    });
    NodeServices {
        vms: node.clone(),
        admission: node,
    }
}

struct Node {
    _deps: Deps,
    _authority: SystemAuthority,
}
