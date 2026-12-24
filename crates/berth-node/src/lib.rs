//! Owns the records of the VMs that run here. VMMs are systemd units, so they outlive this process.

mod admission;
mod vms;

use std::sync::Arc;

use berth_service::{Admission, Deps, VmService};

pub struct NodeServices {
    pub vms: Arc<dyn VmService>,
    pub admission: Arc<dyn Admission>,
}

pub fn new(deps: Deps) -> NodeServices {
    let node = Arc::new(Node { _deps: deps });
    NodeServices {
        vms: node.clone(),
        admission: node,
    }
}

struct Node {
    _deps: Deps,
}
