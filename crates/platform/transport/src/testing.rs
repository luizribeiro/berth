use berth_fleet_core::NodeAddr;
use berth_types::NodeId;

pub fn node(n: u8) -> NodeId {
    NodeId::new([n; 16])
}

pub fn addr(n: u8) -> NodeAddr {
    NodeAddr {
        node: node(n),
        transport_key: [n; 32],
        direct: Vec::new(),
        relays: Vec::new(),
    }
}
