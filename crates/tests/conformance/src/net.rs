//! What a guest reaches through the network of roost, and what it learns from it.

mod guest;
mod host;

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use roost_lower::SocketFile;
use roost_privd_proto::BundleProgram;
use roost_spec::ResolvedForward;
use roost_types::Reach;

pub use self::host::serve;
use self::{
    guest::{Answer, Guest, Protocol},
    host::{Host, OUTSIDE_SERVICE, SERVICE, Setup},
};
use crate::{
    bench::{Bench, Shape},
    qemu::QemuBench,
};

const DNS: u16 = 53;
const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// Where roost lets the guest find the resolvers of its host.
const RESOLVER: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(169, 254, 1, 1),
    Ipv6Addr::new(0xfd62, 0x6572, 0x7468, 0, 0, 0, 0, 0x53),
);

/// A guest on a host with this setup.
fn network(setup: &Setup) -> anyhow::Result<(QemuBench, Host, Guest)> {
    // The most that a VM can have, so that what is closed is closed for all.
    network_of(Shape::small().reaching(Reach::All), setup)
}

fn network_of(shape: Shape, setup: &Setup) -> anyhow::Result<(QemuBench, Host, Guest)> {
    let bench = QemuBench::new(&shape)?;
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

/// The network of a VM may start again once its host has one. The guest does not ask for an address
/// again then, so the one that forwarded ports lead to must not depend on the host.
pub fn guest_has_the_same_address_without_a_network_of_its_host() -> anyhow::Result<()> {
    let (bench, mut host, _) = network(&Setup::default())?;
    let gone = "ip address flush dev uplink scope global; ip address flush dev bridge scope global";
    host.change(&format!("kill $!; {gone}"))?;
    host.start_again()?;
    let mut guest = Guest::connect(&bench.socket(SocketFile::Net))?;
    let (address, _) = guest.lease()?.context("no address")?;
    ensure!(address == guest::ADDRESS.0, "the guest is {address}");
    Ok(())
}

/// The host finds a network after its VMs have started, and with that a resolver.
pub fn guest_finds_names_once_its_host_does() -> anyhow::Result<()> {
    let setup = Setup {
        resolvers: &[],
        ..Setup::default()
    };
    let (bench, mut host, mut guest) = network(&setup)?;
    // Many guests ask only once, so they have to hear of it now.
    let (_, options) = guest.lease()?.context("no address")?;
    let resolver = (6, RESOLVER.0.octets().to_vec());
    ensure!(options.contains(&resolver), "DHCP says {options:?}");
    let resolver = [SocketAddr::new(RESOLVER.0.into(), DNS)];
    let answers = guest.ask(Protocol::Udp, &resolver)?;
    let says_no = answers.values().all(|all| all.contains(&Answer::Forbidden));
    ensure!(says_no, "{answers:?} without a resolver");

    host.change(&format!(
        "echo nameserver {} >/etc/resolv.conf",
        host::RESOLVER.0
    ))?;
    thread::sleep(Duration::from_secs(1));
    let still = guest.ask(Protocol::Udp, &resolver);
    ensure!(still.is_err(), "the network goes on: {still:?}");
    host.start_again()?;
    let mut guest = Guest::connect(&bench.socket(SocketFile::Net))?;
    resolver_answers(&mut guest, RESOLVER.0)
}

/// Each of these with the port at which somebody listens there.
fn at(port: u16, addresses: impl IntoIterator<Item = IpAddr>) -> Vec<SocketAddr> {
    let addresses = addresses.into_iter();
    addresses.map(|address| (address, port).into()).collect()
}

fn both((v4, v6): (Ipv4Addr, Ipv6Addr)) -> [IpAddr; 2] {
    [v4.into(), v6.into()]
}

const PROTOCOLS: [Protocol; 3] = [Protocol::Tcp, Protocol::Udp, Protocol::Ping];

pub fn guest_reaches_only_what_its_vm_may() -> anyhow::Result<()> {
    let internet = at(OUTSIDE_SERVICE, both(host::INTERNET));
    let lan = at(
        OUTSIDE_SERVICE,
        both(host::ROUTER).into_iter().chain(host::LAN),
    );
    let mut own = at(SERVICE, host::OWN);
    own.extend(at(
        OUTSIDE_SERVICE,
        both(host::CONTAINER).into_iter().chain([host::METADATA]),
    ));
    // The guest has a router of its own at this address.
    let router = at(OUTSIDE_SERVICE, [GATEWAY.into()]);
    for (reach, open, closed) in [
        (Reach::Internet, vec![&internet], vec![&lan, &own]),
        (Reach::Lan, vec![&internet, &lan], vec![&own]),
        (Reach::All, vec![&internet, &lan, &own], vec![]),
    ] {
        let shape = Shape::small().reaching(reach);
        let (_bench, _host, mut guest) = network_of(shape, &Setup::default())?;
        let open: Vec<_> = open.into_iter().flatten().copied().collect();
        let closed: Vec<_> = closed.into_iter().flatten().copied().collect();
        let is_there = guest.reaches(Protocol::Ping, &router)?;
        ensure!(!is_there.is_empty(), "the guest's router is not there");
        for protocol in PROTOCOLS {
            let mut closed = closed.clone();
            if protocol != Protocol::Ping {
                closed.extend(&router);
            }
            let found = guest.reaches(protocol, &open)?;
            ensure!(
                found == open.iter().copied().collect(),
                "with {reach}, {protocol:?} only reaches {found:?} of {open:?}"
            );
            // So that no program in the guest waits for something that will never come.
            let expected = match protocol {
                Protocol::Tcp => vec![Answer::Forbidden, Answer::Reset],
                Protocol::Udp | Protocol::Ping => vec![Answer::Forbidden],
            };
            for (service, answers) in guest.ask(protocol, &closed)? {
                ensure!(
                    answers == expected,
                    "with {reach}, {service} answers {answers:?} to {protocol:?}"
                );
            }
        }
    }
    Ok(())
}

fn default_routes() -> String {
    let (v4, v6) = host::ROUTER;
    format!("ip route add default via {v4}; ip route add default via {v6} dev uplink")
}

/// A laptop changes its network, a VPN comes up, a container starts.
pub fn guest_reaches_no_more_when_its_host_changes() -> anyhow::Result<()> {
    let shape = Shape::small().reaching(Reach::Lan);
    let (_bench, mut host, mut guest) = network_of(shape, &Setup::default())?;
    let (v4, v6) = host::INTERNET;
    let internet = at(OUTSIDE_SERVICE, [v4.into(), v6.into()]);
    let container = host::CONTAINER.0;
    for (what, there, back) in [
        (
            "an address becomes its own",
            format!("ip address add {v4} dev lo; ip address add {v6} dev lo"),
            format!("ip address del {v4}/32 dev lo; ip address del {v6}/128 dev lo"),
        ),
        (
            "a route goes somewhere else",
            format!("ip route add {v4} via {container}; ip route add {v6} dev bridge"),
            format!("ip route del {v4}; ip route del {v6}"),
        ),
        (
            "another table comes first",
            format!(
                "ip route add {v4} via {container} table 7; ip rule add to {v4} table 7; \
                 ip route add {v6} dev bridge table 7; ip -6 rule add to {v6} table 7"
            ),
            format!(
                "ip rule del to {v4} table 7; ip -6 rule del to {v6} table 7; \
                 ip route flush table 7; ip -6 route flush table 7"
            ),
        ),
        (
            "nothing leads to the internet",
            "ip route del default; ip -6 route del default".into(),
            default_routes(),
        ),
    ] {
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            let open = guest.reaches(protocol, &internet)?;
            ensure!(open.len() == 2, "before {what}: only {open:?} is open");
            host.change(&there)?;
            let open = guest.reaches(protocol, &internet)?;
            ensure!(
                open.is_empty(),
                "when {what}: {protocol:?} reaches {open:?}"
            );
            host.change(&back)?;
        }
    }
    Ok(())
}

/// A laptop may lose its router for a moment, and the connections of its own programs go on after that.
pub fn guest_keeps_its_connections_when_the_way_is_back() -> anyhow::Result<()> {
    let shape = Shape::small().reaching(Reach::Internet);
    let (_bench, mut host, mut guest) = network_of(shape, &Setup::default())?;
    let internet = SocketAddr::new(host::INTERNET.0.into(), OUTSIDE_SERVICE);
    let mut connection = guest.open(internet)?;
    ensure!(guest.is_heard(&mut connection)?, "nobody hears the guest");
    host.change("ip route del default; ip -6 route del default")?;
    // Whoever calls a neighbour meanwhile makes the launcher look at the host.
    let neighbour = SocketAddr::new(host::LAN[0], OUTSIDE_SERVICE);
    let open = guest.reaches(Protocol::Udp, &[internet, neighbour])?;
    ensure!(open.is_empty(), "{open:?} is open without a router");
    host.change(&default_routes())?;
    let is_heard = guest.is_heard(&mut connection)?;
    ensure!(is_heard, "the connection is lost");
    Ok(())
}

/// A VPN can take over what goes to the internet, and leaves the network that it runs over alone.
pub fn guest_reaches_the_internet_through_a_vpn_of_its_host() -> anyhow::Result<()> {
    let (v4, v6) = host::CONTAINER;
    let halves = format!(
        "ip route add 0.0.0.0/1 via {v4}; ip route add 128.0.0.0/1 via {v4}; \
         ip route add ::/1 via {v6}; ip route add 8000::/1 via {v6}; "
    );
    let table = |family: &str, end: IpAddr| {
        format!(
            "ip {family} route add default via {end} table 7; \
             ip {family} rule add table 7 priority 9; \
             ip {family} rule add table main suppress_prefixlength 0 priority 8; "
        )
    };
    let table4 = table("-4", v4.into());
    let both_tables = table4.clone() + &table("-6", v6.into());
    // The other end of the VPN has the same addresses as the router of the host.
    let internet = both(host::INTERNET).map(|address| format!("ip address add {address} dev"));
    let moves = internet
        .map(|add| format!("outside {add} container; "))
        .concat();
    for changes in [halves, both_tables, table4] {
        let changes = moves.clone() + &changes;
        let setup = Setup {
            changes: &changes,
            ..Setup::default()
        };
        let shape = Shape::small().reaching(Reach::Lan);
        let (_bench, _host, mut guest) = network_of(shape, &setup)?;
        let internet = at(OUTSIDE_SERVICE, both(host::INTERNET));
        let open = guest.reaches(Protocol::Tcp, &internet)?;
        ensure!(open.len() == 2, "only {open:?} is open after {changes}");
        let own = at(SERVICE, host::OWN);
        let open = guest.reaches(Protocol::Tcp, &own)?;
        ensure!(open.is_empty(), "{open:?} is open after {changes}");
        let lan = at(OUTSIDE_SERVICE, [host::ROUTER.0.into()]);
        let open = guest.reaches(Protocol::Tcp, &lan)?;
        ensure!(!open.is_empty(), "no LAN after {changes}");
    }
    Ok(())
}

/// What lies behind a VPN is not where the host is, also if the VPN carries everything.
pub fn guest_does_not_reach_what_is_behind_a_vpn_of_its_host() -> anyhow::Result<()> {
    // Nobody is at the other end, which is enough to see whether the guest may call there.
    let tunnel = |mode| {
        format!(
            "ip tuntap add dev tunnel mode {mode}; ip link set tunnel up; \
             ip address add 10.8.0.2/24 dev tunnel; "
        )
    };
    const END: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 8, 0, 1));
    const HALVES: &str = "ip route add 0.0.0.0/1 dev tunnel; ip route add 128.0.0.0/1 dev tunnel";
    // As the apps of WireGuard write it down for whoever wants to leave out private networks.
    const PARTS: &str = "for part in 0.0.0.0/5 8.0.0.0/7 11.0.0.0/8 12.0.0.0/6 16.0.0.0/4 32.0.0.0/3 \
                         64.0.0.0/2 128.0.0.0/3 160.0.0.0/5 192.0.0.0/9 200.0.0.0/5 208.0.0.0/4; \
                         do ip route add $part dev tunnel; done";
    let [neighbour, behind_router, ..] = host::LAN;
    let internet = at(OUTSIDE_SERVICE, [host::INTERNET.0.into()]);
    for (mode, routes, open, closed) in [
        ("tun", HALVES, vec![neighbour], vec![END, behind_router]),
        ("tap", HALVES, vec![neighbour], vec![END, behind_router]),
        ("tun", PARTS, vec![neighbour, behind_router], vec![END]),
    ] {
        let setup = Setup {
            changes: &(tunnel(mode) + routes),
            ..Setup::default()
        };
        let shape = Shape::small().reaching(Reach::Lan);
        let (_bench, _host, mut guest) = network_of(shape, &setup)?;
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            let found = guest.reaches(protocol, &at(OUTSIDE_SERVICE, open.clone()))?;
            ensure!(
                found.len() == open.len(),
                "only {found:?} with {mode} and {routes}"
            );
            let answers = guest.ask(protocol, &at(OUTSIDE_SERVICE, closed.clone()))?;
            let all_say_no = answers.values().all(|all| all.contains(&Answer::Forbidden));
            ensure!(all_say_no, "{answers:?} with {mode} and {routes}");
        }
        let answers = guest.ask(Protocol::Tcp, &internet)?;
        // Whoever may call hears nothing, or that the other end does not answer.
        let says_no = |all: &Vec<Answer>| all.contains(&Answer::Forbidden);
        ensure!(
            !answers.values().any(says_no),
            "{answers:?} with {mode} and {routes}"
        );
    }

    // The host can have a way of its own for each protocol.
    let (v4, v6) = host::CONTAINER;
    let setup = Setup {
        changes: &format!(
            "ip route add {behind_router} via {v4} table 7; \
             ip rule add to {behind_router} ipproto tcp table 7"
        ),
        ..Setup::default()
    };
    let shape = Shape::small().reaching(Reach::Lan);
    let (_bench, _host, mut guest) = network_of(shape, &setup)?;
    let service = at(OUTSIDE_SERVICE, [behind_router]);
    for (protocol, is_open) in [(Protocol::Tcp, false), (Protocol::Udp, true)] {
        let open = guest.reaches(protocol, &service)?;
        ensure!(!open.is_empty() == is_open, "{protocol:?} reaches {open:?}");
    }

    // A network of the host can lead to the internet for one address family alone.
    let setup = Setup {
        changes: &format!("ip -6 route replace default via {v6} dev bridge"),
        ..Setup::default()
    };
    let shape = Shape::small().reaching(Reach::Lan);
    let (_bench, _host, mut guest) = network_of(shape, &setup)?;
    let open = guest.reaches(Protocol::Tcp, &at(OUTSIDE_SERVICE, [v4.into()]))?;
    ensure!(open.is_empty(), "{open:?} is open");
    Ok(())
}

/// Whoever calls a forwarded port gets an answer, also from where the guest may call nobody.
pub fn guest_answers_whoever_calls_it() -> anyhow::Result<()> {
    const PORTS: [(Protocol, u16, u16); 2] = [(Protocol::Tcp, 2222, 22), (Protocol::Udp, 5353, 53)];
    let forward = |(protocol, host, guest_port)| ResolvedForward {
        protocol: match protocol {
            Protocol::Udp => roost_types::Protocol::Udp,
            _ => roost_types::Protocol::Tcp,
        },
        host: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, host),
        guest_port,
    };
    let shape = Shape {
        forwards: PORTS.map(forward).into(),
        ..Shape::small().reaching(Reach::Internet)
    };
    let (_bench, mut host, mut guest) = network_of(shape, &Setup::default())?;
    // passt opens the ports of the host before it answers anything.
    guest.lease()?.context("no address")?;
    for (outside, address) in [(false, Ipv4Addr::LOCALHOST.into()), (true, host::OWN[0])] {
        for (protocol, port, guest_port) in PORTS {
            let service = SocketAddr::new(address, port);
            let (heard, caller) = thread::scope(|scope| {
                let heard = scope.spawn(|| host.is_answered(outside, protocol, service));
                let caller = guest.answer(protocol, guest_port);
                (heard.join(), caller)
            });
            let caller = caller?.with_context(|| format!("no call to {protocol:?} {service}"))?;
            ensure!(heard.is_ok_and(|heard| heard), "{caller} heard nothing");
        }
    }
    // A neighbour has called, which does not make the others open.
    let others = at(OUTSIDE_SERVICE, host::LAN);
    for protocol in [Protocol::Tcp, Protocol::Udp] {
        let open = guest.reaches(protocol, &others)?;
        ensure!(open.is_empty(), "{protocol:?} reaches {open:?}");
    }
    Ok(())
}

/// Also where somebody only waits, which passt has to show about once a minute. What the guest does by
/// itself is no use of its ports.
pub fn use_of_a_forwarded_port_is_noted() -> anyhow::Result<()> {
    const QUIET: Duration = Duration::from_secs(100);
    let port = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 2222);
    let forward = ResolvedForward {
        protocol: roost_types::Protocol::Tcp,
        host: port,
        guest_port: 22,
    };
    let shape = Shape {
        forwards: vec![forward],
        ..Shape::small().reaching(Reach::Internet)
    };
    let (bench, mut host, mut guest) = network_of(shape, &Setup::default())?;
    let file = bench.port_use();
    let noted = || anyhow::Ok(fs::metadata(&file)?.modified()?);
    let start = noted()?;
    guest.lease()?.context("no address")?;
    guest.router()?.context("no router")?;
    resolver_answers(&mut guest, RESOLVER.0)?;
    let mut own = guest.open(SocketAddr::new(host::INTERNET.0.into(), OUTSIDE_SERVICE))?;
    ensure!(guest.is_heard(&mut own)?, "the internet does not answer");
    ensure!(noted()? == start, "nobody has called the port");

    host.hold(port.into())?;
    let caller = guest.answer(Protocol::Tcp, forward.guest_port)?;
    caller.context("nobody calls")?;
    let called = noted()?;
    ensure!(called != start, "a connection to the port is not noted");
    let since = Instant::now();
    while noted()? == called {
        ensure!(since.elapsed() < QUIET, "a quiet connection is not noted");
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

/// passt ends when something is wrong with a frame, and with it all connections of the guest.
pub fn guest_cannot_end_its_network() -> anyhow::Result<()> {
    let shape = Shape::small().reaching(Reach::Internet);
    let (_bench, _host, mut guest) = network_of(shape, &Setup::default())?;
    let internet = [SocketAddr::new(host::INTERNET.0.into(), OUTSIDE_SERVICE)];
    let whole = guest::packet(Protocol::Tcp, 1, internet[0]);
    for length in [
        0,
        1,
        13,
        14,
        15,
        33,
        34,
        53,
        65_535,
        65_536,
        70_000,
        1 << 20,
    ] {
        let mut frame = whole.clone();
        frame.resize(length, 0xff);
        guest.send(&frame)?;
    }
    for at in 0..whole.len() {
        for byte in [0, 1, 0x7f, 0xff] {
            let mut frame = whole.clone();
            frame[at] = byte;
            guest.send(&frame)?;
        }
    }
    let open = guest.reaches(Protocol::Tcp, &internet)?;
    ensure!(!open.is_empty(), "the network is gone");
    Ok(())
}
