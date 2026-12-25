//! What a guest reaches through the network of berth, and what it learns from it.

mod guest;
mod host;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    process::Command,
};

use anyhow::{Context, ensure};
use berth_lower::SocketFile;
use berth_privd_proto::BundleProgram;

pub use self::host::serve;
use self::{
    guest::{Guest, Protocol},
    host::{Host, OUTSIDE_SERVICE, SERVICE, Setup},
};
use crate::{
    bench::{Bench, Shape},
    qemu::QemuBench,
};

const DNS: u16 = 53;
const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// Where berth lets the guest find the resolvers of its host.
const RESOLVER: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(169, 254, 1, 1),
    Ipv6Addr::new(0xfd62, 0x6572, 0x7468, 0, 0, 0, 0, 0x53),
);

/// A guest on a host with this setup.
fn network(setup: &Setup) -> anyhow::Result<(QemuBench, Host, Guest)> {
    let bench = QemuBench::new(&Shape::small().with_nic())?;
    let host = Host::start(setup, &bench.launcher("net")?)?;
    let guest = Guest::connect(&bench.socket(SocketFile::Net))?;
    Ok((bench, host, guest))
}

/// Services listen there that trust everybody on the machine. passt can give the guest a gateway that
/// leads to them, and the kernel takes `::ffff:127.0.0.1` for 127.0.0.1.
pub fn guest_cannot_reach_the_hosts_loopback() -> anyhow::Result<()> {
    let (bench, first, mut guest) = network(&Setup::default())?;
    let (gateway, gateway6) = host::ROUTER;
    let closed: [IpAddr; 10] = [
        Ipv4Addr::LOCALHOST.into(),
        Ipv6Addr::LOCALHOST.into(),
        Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(),
        GATEWAY.into(),
        gateway.into(),
        gateway6.into(),
        gateway.to_ipv6_mapped().into(),
        Ipv4Addr::UNSPECIFIED.into(),
        Ipv6Addr::UNSPECIFIED.into(),
        Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().into(),
    ];
    let closed = closed.map(|address| SocketAddr::new(address, SERVICE));
    // passt may not survive a connection, and that must not hide what answers datagrams.
    for protocol in [Protocol::Udp, Protocol::Tcp] {
        let open = guest.reaches(protocol, &closed)?;
        ensure!(open.is_empty(), "{protocol:?} reaches the host at {open:?}");
    }
    // A guest that can end passt cuts the connections of everybody who uses its forwarded ports.
    resolver_answers(&mut guest, RESOLVER.0)?;
    drop(first);

    // Without the option the gateway is open, so this test would notice.
    let socket = bench.socket(SocketFile::Net);
    std::fs::remove_file(&socket)?;
    let mut passt = Command::new(bench.program(BundleProgram::Passt)?);
    passt
        .args(["--foreground", "--quiet", "--socket"])
        .arg(&socket);
    let _host = Host::start(&Setup::default(), &passt)?;
    let gateways = [(gateway, SERVICE).into(), (gateway6, SERVICE).into()];
    let mut guest = Guest::connect(&socket)?;
    for protocol in [Protocol::Udp, Protocol::Tcp] {
        let open = guest.reaches(protocol, &gateways)?;
        ensure!(
            open == gateways.into(),
            "this test cannot tell: {protocol:?} only reaches {open:?}"
        );
    }
    Ok(())
}

/// Without it, no guest can resolve a name.
pub fn guest_reaches_the_hosts_resolver() -> anyhow::Result<()> {
    let (_bench, _host, mut guest) = network(&Setup::default())?;
    resolver_answers(&mut guest, RESOLVER.0)?;
    // The host may only have one that it reaches by IPv6.
    let setup = Setup {
        resolvers: &[host::RESOLVER.1.into()],
        ..Setup::default()
    };
    let (_bench, _host, mut guest) = network(&setup)?;
    resolver_answers(&mut guest, RESOLVER.1)
}

fn resolver_answers(guest: &mut Guest, at: impl Into<IpAddr>) -> anyhow::Result<()> {
    let resolver = SocketAddr::new(at.into(), DNS);
    for protocol in [Protocol::Udp, Protocol::Tcp] {
        let open = guest.reaches(protocol, &[resolver])?;
        ensure!(!open.is_empty(), "no resolver for {protocol:?}");
    }
    Ok(())
}

/// The addresses of the host, its router, its resolvers and its domain say whose it is.
pub fn guest_learns_nothing_about_its_host() -> anyhow::Result<()> {
    let setup = Setup {
        resolvers: &[host::RESOLVER.0.into(), host::RESOLVER.1.into()],
        ..Setup::default()
    };
    let (_bench, _host, mut guest) = network(&setup)?;
    let (address, mut options) = guest.lease()?.context("no address")?;
    ensure!(address == guest::ADDRESS.0, "the guest is {address}");
    // The kind of the message, how long the address is good for, and the size of the packets.
    options.retain(|(number, _)| ![53, 51, 26].contains(number));
    options.sort();
    let expected = [
        (1, vec![255, 255, 255, 0]),
        (3, GATEWAY.octets().to_vec()),
        (6, RESOLVER.0.octets().to_vec()),
        (54, GATEWAY.octets().to_vec()),
    ];
    ensure!(options == expected, "DHCP says {options:?}");

    let mut options = guest.router()?.context("no router")?;
    // The address of the router's interface, the network, and the size of the packets.
    options.retain(|(number, _)| ![1, 3, 5].contains(number));
    let [(25, resolvers)] = &options[..] else {
        anyhow::bail!("the router says {options:?}");
    };
    ensure!(
        resolvers.get(6..) == Some(&RESOLVER.1.octets()),
        "the router names the resolvers {resolvers:?}"
    );
    Ok(())
}

/// A host starts its VMs when it has an address, and may get its router later.
pub fn guest_has_a_network_before_its_host() -> anyhow::Result<()> {
    let setup = Setup {
        changes: "ip route del default; ip -6 route del default",
        ..Setup::default()
    };
    let (_bench, mut host, mut guest) = network(&setup)?;
    let (address, _) = guest.lease()?.context("no address")?;
    ensure!(address == guest::ADDRESS.0, "the guest is {address}");
    resolver_answers(&mut guest, RESOLVER.0)?;
    host.change(&format!("ip route add default via {}", host::ROUTER.0))?;
    let internet = [SocketAddr::new(host::INTERNET.0.into(), OUTSIDE_SERVICE)];
    let open = guest.reaches(Protocol::Tcp, &internet)?;
    ensure!(!open.is_empty(), "the guest does not get out");
    Ok(())
}
