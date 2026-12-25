use std::fs;

use berth_agent_proto::{AgentHello, PROTO};

pub fn hello() -> AgentHello {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    AgentHello {
        proto: PROTO,
        version: env!("CARGO_PKG_VERSION").into(),
        boot_id: boot_id.trim().into(),
    }
}
