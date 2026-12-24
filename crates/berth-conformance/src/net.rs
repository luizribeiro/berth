//! What a guest reaches through passt. The host is a network namespace that has a service on its
//! loopback address, a resolver and no way out, so nothing here can touch the real network.

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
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

const GUEST: [u8; 4] = [192, 0, 2, 2];
const GATEWAY: [u8; 4] = [192, 0, 2, 1];
const GUEST_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const SERVICE: u16 = 4242;
/// Where berth lets the guest find the host's resolver.
const RESOLVER: [u8; 4] = [169, 254, 1, 1];
const DNS: u16 = 53;

/// passt copies the address and the gateway of the host. QEMU is only a program that listens. The
/// resolver has an address of its own, because passt finds one on 127.0.0.1 without being told.
const HOST: &str = r#"
set -e
mount --bind "$1" "$(readlink -f /etc/resolv.conf)"
ip link set lo up
ip address add 198.51.100.53/32 dev lo
ip link add uplink type dummy
ip address add 192.0.2.2/24 dev uplink
ip link set uplink up
ip route add default via 192.0.2.1
"$2" -machine none -nodefaults -display none \
    -chardev socket,id=service,host=127.0.0.1,port=4242,server=on,wait=off \
    -chardev socket,id=resolver,host=198.51.100.53,port=53,server=on,wait=off &
until [ "$(grep -c ' 00000000:0000 0A ' /proc/net/tcp)" = 2 ]; do sleep 0.05; done
shift 2
exec "$@"
"#;

struct Network {
    _programs: Running,
    _resolv_conf: NamedTempFile,
}

fn network(service: &Path, program: &Command) -> anyhow::Result<Network> {
    let mut resolv_conf = NamedTempFile::new()?;
    resolv_conf.write_all(b"nameserver 198.51.100.53\n")?;
    let options = ["--net", "--pid", "--mount-proc", "--fork", "--kill-child"];
    let args = [resolv_conf.path().as_os_str(), service.as_os_str()];
    Ok(Network {
        _programs: Running::start(&mut namespace(&options, HOST, &args, program))?,
        _resolv_conf: resolv_conf,
    })
}

/// passt can give the guest a gateway that leads to the host's loopback address, where services
/// listen that trust everybody on the machine.
pub fn guest_cannot_reach_the_hosts_loopback() -> anyhow::Result<()> {
    let bench = QemuBench::new(&Shape::small().with_nic())?;
    let service = bench.program(BundleProgram::Qemu)?;
    let socket = bench.socket(SocketFile::Net);

    let first = network(service, &bench.launcher("net")?)?;
    ensure!(
        !is_open(&socket, GATEWAY, SERVICE)?,
        "the guest reaches the host's loopback"
    );
    drop(first);

    // Without the option it is open, so this test would notice.
    std::fs::remove_file(&socket)?;
    let mut passt = Command::new(bench.program(BundleProgram::Passt)?);
    passt
        .args(["--foreground", "--quiet", "--socket"])
        .arg(&socket);
    let _network = network(service, &passt)?;
    ensure!(is_open(&socket, GATEWAY, SERVICE)?, "this test cannot tell");
    Ok(())
}

/// Without it, no guest can resolve a name.
pub fn guest_reaches_the_hosts_resolver() -> anyhow::Result<()> {
    let bench = QemuBench::new(&Shape::small().with_nic())?;
    let service = bench.program(BundleProgram::Qemu)?;
    let _network = network(service, &bench.launcher("net")?)?;
    let socket = bench.socket(SocketFile::Net);
    ensure!(is_open(&socket, RESOLVER, DNS)?, "nobody answers");
    Ok(())
}

/// Whether something accepts a connection of the guest.
fn is_open(socket: &Path, address: [u8; 4], port: u16) -> anyhow::Result<bool> {
    let mut guest = Guest::connect(socket)?;
    // Whoever answers this also handles what comes next.
    guest.send(&arp_request())?;
    let answered = |frame: &[u8]| frame.get(12..14) == Some(&[0x08, 0x06]);
    ensure!(
        guest.receives(answered, Duration::from_secs(10))?,
        "passt is silent"
    );
    guest.send(&syn(address, port))?;
    let accepted = |frame: &[u8]| {
        const SYN_ACK: u8 = 0x12;
        let port = port.to_be_bytes();
        frame.get(12..14) == Some(&[0x08, 0x00])
            && frame.get(26..30) == Some(&address)
            && frame.get(34..36) == Some(&port)
            && frame.get(47) == Some(&SYN_ACK)
    };
    guest.receives(accepted, Duration::from_secs(5))
}

/// Speaks as QEMU does: every Ethernet frame comes after its length.
struct Guest {
    socket: UnixStream,
    received: Vec<u8>,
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
        })
    }

    fn send(&mut self, frame: &[u8]) -> anyhow::Result<()> {
        let length = u32::try_from(frame.len())?;
        self.socket.write_all(&length.to_be_bytes())?;
        Ok(self.socket.write_all(frame)?)
    }

    fn receives(&mut self, wanted: impl Fn(&[u8]) -> bool, time: Duration) -> anyhow::Result<bool> {
        let start = Instant::now();
        while start.elapsed() < time {
            while let Some(frame) = self.frame() {
                if wanted(&frame) {
                    return Ok(true);
                }
            }
            let mut buffer = [0; 4096];
            match self.socket.read(&mut buffer) {
                Ok(0) => bail!("passt hung up"),
                Ok(count) => self.received.extend(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    fn frame(&mut self) -> Option<Vec<u8>> {
        let length = u32::from_be_bytes(self.received.get(..4)?.try_into().ok()?);
        let end = 4 + usize::try_from(length).ok()?;
        self.received.get(..end)?;
        Some(self.received.drain(..end).skip(4).collect())
    }
}

fn ethernet(kind: u16, payload: &[&[u8]]) -> Vec<u8> {
    let broadcast = [0xff; 6];
    [
        &broadcast[..],
        &GUEST_MAC,
        &kind.to_be_bytes(),
        &payload.concat(),
    ]
    .concat()
}

fn arp_request() -> Vec<u8> {
    // IPv4 over Ethernet, a request.
    let kind = [0, 1, 8, 0, 6, 4, 0, 1];
    ethernet(0x0806, &[&kind, &GUEST_MAC, &GUEST, &[0; 6], &GATEWAY])
}

fn syn(address: [u8; 4], port: u16) -> Vec<u8> {
    let mut tcp = [0; 20];
    tcp[..2].copy_from_slice(&40_000u16.to_be_bytes());
    tcp[2..4].copy_from_slice(&port.to_be_bytes());
    tcp[12] = 5 << 4; // the length of this header in words
    tcp[13] = 0x02; // SYN
    tcp[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
    let pseudo_header = [&GUEST[..], &address, &[0, 6, 0, 20], &tcp].concat();
    tcp[16..18].copy_from_slice(&checksum(&pseudo_header));

    let mut ip = [0; 20];
    ip[0] = 0x45; // version 4, a header of five words
    ip[3] = 40; // the length of everything
    ip[8] = 64; // hops
    ip[9] = 6; // TCP
    ip[12..16].copy_from_slice(&GUEST);
    ip[16..].copy_from_slice(&address);
    let sum = checksum(&ip);
    ip[10..12].copy_from_slice(&sum);
    ethernet(0x0800, &[&ip, &tcp])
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
