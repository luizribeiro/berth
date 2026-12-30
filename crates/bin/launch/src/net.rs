//! The network of a VM. passt makes connections of the host out of the frames of a guest, wherever they
//! go, so this program stays between the two and passes on only what the VM may reach.

mod frames;
mod judge;
mod mark;
mod names;
mod place;
mod relay;
mod routes;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
};

use anyhow::Context;
use roost_privd_proto::{BundleProgram, NetProcess, SocketFile};
use roost_types::Protocol;
use rustix::io::{FdFlags, fcntl_setfd};

use self::{
    judge::{Limits, Rules},
    mark::Mark,
    names::{Names, Resolver},
    relay::Passt,
    routes::Routes,
};
use crate::{
    Launcher, privileges, refused,
    vmm::{own_files_only, remove_socket},
};

/// What the guest is told about its network is the same on every host. passt would give it the address
/// of the host, and none at all on a host that has no default route yet.
#[doc(alias = "net.address")]
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// An older passt than the one of roost's bundle does not use it on a host that has no IPv4 address when
/// the network starts. The guest is 169.254.2.1 then, and its router the second of these.
const ROUTERS: [IpAddr; 2] = [
    IpAddr::V4(GATEWAY),
    IpAddr::V4(Ipv4Addr::new(169, 254, 2, 2)),
];

/// Queries that the guest sends here go to the host's own resolver, which may listen on an address
/// that only the host can reach.
const RESOLVER: Ipv4Addr = Ipv4Addr::new(169, 254, 1, 1);
/// The same for a host that knows its resolver by an IPv6 address. passt only passes queries on within
/// one address family.
const RESOLVER6: Ipv6Addr = Ipv6Addr::new(0xfd62, 0x6572, 0x7468, 0, 0, 0, 0, 0x53);
const RESOLVERS: [IpAddr; 2] = [IpAddr::V4(RESOLVER), IpAddr::V6(RESOLVER6)];
const RESOLV_CONF: &str = "/etc/resolv.conf";
/// Where the kernel has the settings of its firewall, if it uses that.
const FIREWALL: &str = "/proc/sys/net/netfilter";

pub fn run(launcher: &Launcher) -> anyhow::Result<()> {
    let Some(net) = &launcher.launch.net else {
        return Ok(());
    };
    check_ports(net, first_free_port()?)?;
    privileges::drop_to_vm(&launcher.paths, &launcher.vm)?;
    own_files_only();
    let socket = launcher.paths.vm_socket(&launcher.vm, SocketFile::Net);
    remove_socket(&socket)?;
    let names = Names::read(Path::new(RESOLV_CONF));
    let limits = Limits::read(Path::new(FIREWALL));
    let routes = Routes::new().context("asking for the routes of this host")?;

    // It has no name, so nobody can go past this program.
    let (ours, passts) = UnixStream::pair()?;
    fcntl_setfd(&passts, FdFlags::empty())?;
    let mut command = launcher.command(BundleProgram::Passt)?;
    command
        .args(["--fd", &passts.as_raw_fd().to_string()])
        .args(arguments(net, names.known()));
    let passt = Passt {
        child: command.spawn().context("starting passt")?,
        stream: ours,
    };
    // Otherwise nobody would notice when passt closes it. passt also ends when `stream` is closed.
    drop(passts);

    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    let mark = Mark::new(launcher.paths.vm_port_use(&launcher.vm));
    relay::run(&listener, passt, rules(net), limits, names, routes, mark)
}

fn rules(net: &NetProcess) -> Rules {
    let ports = |protocol| {
        let forwards = net.forwards.iter();
        let forwards = forwards.filter(move |forward| forward.protocol == protocol);
        forwards.map(|forward| forward.guest_port).collect()
    };
    Rules {
        reach: net.reach,
        tcp: ports(Protocol::Tcp),
        udp: ports(Protocol::Udp),
    }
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

fn arguments(net: &NetProcess, resolvers: &[Resolver]) -> Vec<String> {
    let mut args: Vec<String> = [
        "--foreground",
        "--quiet",
        // Otherwise the guest reaches services that only listen on the host's loopback address.
        "--no-map-gw",
        "--address",
        &GUEST.to_string(),
        "--netmask",
        &NETMASK.to_string(),
        "--gateway",
        &GATEWAY.to_string(),
        // They say to whom the host belongs.
        "--no-dhcp-search",
    ]
    .map(str::to_owned)
    .into();
    if resolvers.is_empty() {
        // The host may find one later, and most guests never ask again whether there is one.
        args.extend(["--dns".to_owned(), RESOLVER.to_string()]);
    }
    // passt reads the file as well, and tells the guest about every resolver that is missing here.
    for Resolver { guest, host } in resolvers {
        for (flag, address) in [
            ("--dns", guest),
            ("--dns-forward", guest),
            ("--dns-host", host),
        ] {
            args.extend([flag.to_owned(), address.to_string()]);
        }
    }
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
    use roost_privd_proto::HostForward;
    use roost_types::{Mac, Reach};

    use super::*;

    #[test]
    fn a_port_that_needs_privileges_is_refused() {
        let net = NetProcess {
            mac: Mac::new([2, 0, 0, 0, 0, 1]),
            reach: Reach::Lan,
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
            reach: Reach::Lan,
            forwards: vec![
                forward(Protocol::Tcp, "127.0.0.1:2222", 22),
                forward(Protocol::Udp, "0.0.0.0:5353", 53),
            ],
        };
        let args = arguments(&net, &[]);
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
        assert!(
            !arguments(&closed, &[])
                .iter()
                .any(|arg| arg.contains("-ports"))
        );
    }
}
