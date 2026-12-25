//! What a guest reaches through passt. The host is a network namespace that has a service on its
//! loopback addresses, a resolver and no way out, so nothing here can touch the real network. The guest
//! is this process, because the kernel of a real one refuses to send some of these packets.

use std::{
    collections::BTreeSet,
    env,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket},
    os::unix::net::UnixStream,
    path::Path,
    process::{Command, ExitCode},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use berth_lower::SocketFile;
use berth_privd_proto::BundleProgram;
use tempfile::NamedTempFile;

use crate::{
    bench::{Bench, Shape},
    namespace::namespace,
    qemu::{QemuBench, Running},
};

/// The host's own addresses, as passt gives them to the guest.
const GUEST: (Ipv4Addr, Ipv6Addr) = (Ipv4Addr::new(192, 0, 2, 2), documentation(2));
const GATEWAY: (Ipv4Addr, Ipv6Addr) = (Ipv4Addr::new(192, 0, 2, 1), documentation(1));
const GUEST_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const SERVICE: u16 = 4242;
/// The resolver has an address of its own, because passt finds one on 127.0.0.1 without being told.
const HOSTS_RESOLVER: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 53);
/// Where berth lets the guest find it.
const RESOLVER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)), DNS);
const DNS: u16 = 53;

const fn documentation(host: u16) -> Ipv6Addr {
    Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, host)
}

/// passt copies the addresses and the gateways of the host.
const HOST: &str = r#"
set -e
mount --bind "$1" "$(readlink -f /etc/resolv.conf)"
ip link set lo up
ip address add 198.51.100.53/32 dev lo
ip link add uplink type dummy
ip address add 192.0.2.2/24 dev uplink
ip address add 2001:db8::2/64 dev uplink nodad
ip link set uplink up
ip route add default via 192.0.2.1
ip route add default via 2001:db8::1 dev uplink
BERTH_CONFORMANCE_SERVE=1 "$2" &
until [ "$(grep -c ' 00000000:0000 0A ' /proc/net/tcp)" = 2 ]; do sleep 0.05; done
shift 2
# As in user mode. Newer versions of passt cannot give up being root in a namespace with one account.
exec unshare --user --map-user=1000 --map-group=1000 "$@"
"#;

/// Set for the process that is the host's services.
const SERVE: &str = "BERTH_CONFORMANCE_SERVE";

/// Runs the host's services if this process was started for that. They accept every connection and
/// send every datagram back.
pub fn serve() -> Option<ExitCode> {
    env::var_os(SERVE)?;
    match listen() {
        // Whoever ends the namespace ends this, too.
        Ok(_listeners) => loop {
            thread::park();
        },
        Err(error) => {
            eprintln!("the host's services: {error}");
            Some(ExitCode::FAILURE)
        }
    }
}

fn listen() -> io::Result<Vec<TcpListener>> {
    // The script waits for the last two, and only for TCP.
    let services = [
        SocketAddr::from((Ipv6Addr::LOCALHOST, SERVICE)),
        SocketAddr::from((Ipv4Addr::LOCALHOST, SERVICE)),
        SocketAddr::from((HOSTS_RESOLVER, DNS)),
    ];
    for service in services {
        let socket = UdpSocket::bind(service)?;
        thread::spawn(move || {
            let mut buffer = [0; 2048];
            while let Ok((count, from)) = socket.recv_from(&mut buffer) {
                let _ = socket.send_to(&buffer[..count], from);
            }
        });
    }
    services.into_iter().map(TcpListener::bind).collect()
}

struct Network {
    _programs: Running,
    _resolv_conf: NamedTempFile,
}

fn network(program: &Command) -> anyhow::Result<Network> {
    let mut resolv_conf = NamedTempFile::new()?;
    writeln!(resolv_conf, "nameserver {HOSTS_RESOLVER}")?;
    let options = ["--net", "--pid", "--mount-proc", "--fork", "--kill-child"];
    let services = env::current_exe()?;
    let args = [resolv_conf.path().as_os_str(), services.as_os_str()];
    Ok(Network {
        _programs: Running::start(&mut namespace(&options, HOST, &args, program))?,
        _resolv_conf: resolv_conf,
    })
}

/// Services listen there that trust everybody on the machine. passt can give the guest a gateway that
/// leads to them, and the kernel takes `::ffff:127.0.0.1` for 127.0.0.1.
pub fn guest_cannot_reach_the_hosts_loopback() -> anyhow::Result<()> {
    let bench = QemuBench::new(&Shape::small().with_nic())?;
    let socket = bench.socket(SocketFile::Net);

    let first = network(&bench.launcher("net")?)?;
    let mut guest = Guest::connect(&socket)?;
    let (gateway, gateway6) = GATEWAY;
    let closed: [IpAddr; 9] = [
        Ipv4Addr::LOCALHOST.into(),
        Ipv6Addr::LOCALHOST.into(),
        Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(),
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
    resolver_answers(&mut guest)?;
    drop(first);

    // Without the option the gateway is open, so this test would notice.
    std::fs::remove_file(&socket)?;
    let mut passt = Command::new(bench.program(BundleProgram::Passt)?);
    passt
        .args(["--foreground", "--quiet", "--socket"])
        .arg(&socket);
    let _network = network(&passt)?;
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
    let bench = QemuBench::new(&Shape::small().with_nic())?;
    let _network = network(&bench.launcher("net")?)?;
    resolver_answers(&mut Guest::connect(&bench.socket(SocketFile::Net))?)
}

fn resolver_answers(guest: &mut Guest) -> anyhow::Result<()> {
    for protocol in [Protocol::Udp, Protocol::Tcp] {
        let open = guest.reaches(protocol, &[RESOLVER])?;
        ensure!(!open.is_empty(), "no resolver for {protocol:?}");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Tcp = 6,
    Udp = 17,
}

/// Speaks as QEMU does: every Ethernet frame comes after its length.
struct Guest {
    socket: UnixStream,
    received: Vec<u8>,
    next_port: u16,
}

impl Guest {
    fn connect(path: &Path) -> anyhow::Result<Self> {
        let start = Instant::now();
        let socket = loop {
            match UnixStream::connect(path) {
                Ok(socket) => break socket,
                Err(_) if start.elapsed() < Duration::from_secs(30) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error).context("the network does not start"),
            }
        };
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        Ok(Self {
            socket,
            received: Vec::new(),
            next_port: 40_000,
        })
    }

    /// Which of these answer.
    fn reaches(
        &mut self,
        protocol: Protocol,
        to: &[SocketAddr],
    ) -> anyhow::Result<BTreeSet<SocketAddr>> {
        let first = self.next_port;
        for to in to {
            self.send(&packet(protocol, self.next_port, *to))?;
            self.next_port += 1;
        }
        let start = Instant::now();
        let mut open = BTreeSet::new();
        while open.len() < to.len() && start.elapsed() < Duration::from_secs(5) {
            let frames = self.receive()?;
            let answers = frames.iter().filter_map(|frame| answer(frame));
            let ports = answers.filter_map(|(of, port)| (of == protocol).then_some(port));
            let asked = ports.filter_map(|port| to.get(usize::from(port.checked_sub(first)?)));
            open.extend(asked);
        }
        Ok(open)
    }

    fn send(&mut self, frame: &[u8]) -> anyhow::Result<()> {
        let length = u32::try_from(frame.len())?;
        self.socket.write_all(&length.to_be_bytes())?;
        Ok(self.socket.write_all(frame)?)
    }

    /// The frames that came within a moment.
    fn receive(&mut self) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut buffer = [0; 4096];
        match self.socket.read(&mut buffer) {
            Ok(0) => bail!("passt hung up"),
            Ok(count) => self.received.extend(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("passt hung up"),
        }
        Ok(std::iter::from_fn(|| self.frame()).collect())
    }

    fn frame(&mut self) -> Option<Vec<u8>> {
        let length = u32::from_be_bytes(self.received.get(..4)?.try_into().ok()?);
        let end = 4 + usize::try_from(length).ok()?;
        self.received.get(..end)?;
        Some(self.received.drain(..end).skip(4).collect())
    }
}

/// The first packet of a connection, or a datagram, in an Ethernet frame to everybody.
fn packet(protocol: Protocol, from: u16, to: SocketAddr) -> Vec<u8> {
    const SYN: u8 = 0x02;
    let mut segment = [from.to_be_bytes(), to.port().to_be_bytes()].concat();
    let checksum_at = match protocol {
        Protocol::Tcp => {
            segment.resize(20, 0);
            segment[12] = 5 << 4; // the length of this header in words
            segment[13] = SYN;
            segment[14..16].copy_from_slice(&u16::MAX.to_be_bytes()); // window
            16
        }
        Protocol::Udp => {
            segment.extend([0, 12, 0, 0]); // the length of everything
            segment.extend(b"ping");
            6
        }
    };
    let length = segment.len() as u8;
    let number = protocol as u8;
    let addresses = match to.ip() {
        IpAddr::V4(to) => [GUEST.0.octets(), to.octets()].concat(),
        IpAddr::V6(to) => [GUEST.1.octets(), to.octets()].concat(),
    };
    let sum = checksum(&[&addresses[..], &[0, number, 0, length], &segment].concat());
    segment[checksum_at..][..2].copy_from_slice(&sum);

    let (kind, mut header) = match to {
        // Version 4 with a header of five words, the length of everything, 64 hops.
        SocketAddr::V4(_) => (
            0x0800u16,
            vec![0x45, 0, 0, 20 + length, 0, 0, 0, 0, 64, number, 0, 0],
        ),
        SocketAddr::V6(_) => (0x86dd, vec![0x60, 0, 0, 0, 0, length, number, 64]),
    };
    header.extend(addresses);
    if to.is_ipv4() {
        let sum = checksum(&header);
        header[10..12].copy_from_slice(&sum);
    }
    let kind = kind.to_be_bytes();
    [&[0xff; 6][..], &GUEST_MAC, &kind, &header, &segment].concat()
}

/// The port of the guest that somebody accepted a connection from, or sent a datagram to.
fn answer(frame: &[u8]) -> Option<(Protocol, u16)> {
    const SYN_ACK: u8 = 0x12;
    let packet = frame.get(14..)?;
    let (number, segment) = match frame.get(12..14)? {
        [0x08, 0x00] => (packet.get(9)?, packet.get(20..)?),
        [0x86, 0xdd] => (packet.get(6)?, packet.get(40..)?),
        _ => return None,
    };
    let protocol = match number {
        6 if segment.get(13) == Some(&SYN_ACK) => Protocol::Tcp,
        17 => Protocol::Udp,
        _ => return None,
    };
    let port = segment.get(2..4)?.try_into().ok()?;
    Some((protocol, u16::from_be_bytes(port)))
}

fn checksum(bytes: &[u8]) -> [u8; 2] {
    let (words, _) = bytes.as_chunks();
    let words = words.iter().map(|word| u16::from_be_bytes(*word));
    let sum: u32 = words.map(u32::from).sum();
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = (sum & 0xffff) + (sum >> 16);
    let [_, _, high, low] = (!sum).to_be_bytes();
    [high, low]
}
