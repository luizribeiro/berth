use std::net::Ipv4Addr;

use anyhow::Context;
use berth_privd_proto::{BundleProgram, NetProcess, SocketFile};
use berth_types::Protocol;

use crate::{Launcher, become_program, privileges, refused, vmm::remove_socket};

/// Queries that the guest sends here go to the host's own resolver, which may listen on an address
/// that only the host can reach.
const RESOLVER: Ipv4Addr = Ipv4Addr::new(169, 254, 1, 1);

pub fn run(launcher: &Launcher) -> anyhow::Result<()> {
    let Some(net) = &launcher.launch.net else {
        return Ok(());
    };
    check_ports(net, first_free_port()?)?;
    privileges::drop_to_vm(&launcher.paths, &launcher.vm)?;
    let socket = launcher.paths.vm_socket(&launcher.vm, SocketFile::Net);
    remove_socket(&socket)?;
    let mut command = launcher.command(BundleProgram::Passt)?;
    command.arg("--socket").arg(&socket).args(arguments(net));
    become_program(command)
}

/// From here on, a port needs no privileges.
fn first_free_port() -> anyhow::Result<u16> {
    const SETTING: &str = "/proc/sys/net/ipv4/ip_unprivileged_port_start";
    let text = std::fs::read_to_string(SETTING).with_context(|| format!("reading {SETTING}"))?;
    // It can be one more than the last port.
    Ok(text.trim().parse::<u32>()?.try_into().unwrap_or(u16::MAX))
}

/// The network of a VM has no privileges, so passt would fail at every start.
fn check_ports(net: &NetProcess, first_free: u16) -> anyhow::Result<()> {
    let mut hosts = net.forwards.iter().map(|forward| forward.host);
    match hosts.find(|host| host.port() < first_free) {
        Some(host) => Err(refused(format!(
            "{host} cannot be forwarded: only ports from {first_free} on are free for VMs, \
             see net.ipv4.ip_unprivileged_port_start"
        ))),
        None => Ok(()),
    }
}

fn arguments(net: &NetProcess) -> Vec<String> {
    let resolver = RESOLVER.to_string();
    let mut args: Vec<String> = [
        "--foreground",
        "--quiet",
        // Otherwise the guest reaches services that only listen on the host's loopback address.
        "--no-map-gw",
        "--dns-forward",
        &resolver,
    ]
    .map(str::to_owned)
    .into();
    for forward in &net.forwards {
        let flag = match forward.protocol {
            Protocol::Tcp => "--tcp-ports",
            Protocol::Udp => "--udp-ports",
        };
        let (address, port) = (forward.host.ip(), forward.host.port());
        args.push(flag.to_owned());
        args.push(format!("{address}/{port}:{}", forward.guest_port));
    }
    args
}

#[cfg(test)]
mod tests {
    use berth_privd_proto::HostForward;
    use berth_types::Mac;

    use super::*;

    #[test]
    fn a_port_that_needs_privileges_is_refused() {
        let net = NetProcess {
            mac: Mac::new([2, 0, 0, 0, 0, 1]),
            forwards: vec![HostForward {
                protocol: Protocol::Tcp,
                host: "0.0.0.0:80".parse().unwrap(),
                guest_port: 8080,
            }],
        };
        assert!(crate::is_refusal(&check_ports(&net, 1024).unwrap_err()));
        check_ports(&net, 80).unwrap();
    }

    #[test]
    fn only_declared_ports_are_forwarded_and_the_host_stays_closed() {
        let forward = |protocol, host: &str, guest_port| HostForward {
            protocol,
            host: host.parse().unwrap(),
            guest_port,
        };
        let net = NetProcess {
            mac: Mac::new([2, 0, 0, 0, 0, 1]),
            forwards: vec![
                forward(Protocol::Tcp, "127.0.0.1:2222", 22),
                forward(Protocol::Udp, "0.0.0.0:5353", 53),
            ],
        };
        let args = arguments(&net);
        assert!(args.contains(&"--no-map-gw".to_owned()));
        assert_eq!(
            args[args.len() - 4..],
            [
                "--tcp-ports",
                "127.0.0.1/2222:22",
                "--udp-ports",
                "0.0.0.0/5353:53"
            ]
        );
        let closed = NetProcess {
            forwards: Vec::new(),
            ..net
        };
        assert!(!arguments(&closed).iter().any(|arg| arg.contains("-ports")));
    }
}
