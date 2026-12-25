//! A guest that is this process, because the kernel of a real one refuses to send some of these
//! packets.

use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};

/// passt takes whatever address the guest uses.
pub const ADDRESS: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(10, 0, 2, 15),
    Ipv6Addr::new(0x2001, 0xdb8, 7, 0, 0, 0, 0, 0x77),
);
pub const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const PATIENCE: Duration = Duration::from_secs(5);

const IPV4: [u8; 2] = [0x08, 0x00];
const IPV6: [u8; 2] = [0x86, 0xdd];
const ICMPV6: u8 = 58;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp = 6,
    Udp = 17,
}

/// Speaks as QEMU does: every Ethernet frame comes after its length.
pub struct Guest {
    socket: UnixStream,
    received: Vec<u8>,
    next_port: u16,
}

impl Guest {
    pub fn connect(path: &Path) -> anyhow::Result<Self> {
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
    pub fn reaches(
        &mut self,
        protocol: Protocol,
        to: &[SocketAddr],
    ) -> anyhow::Result<BTreeSet<SocketAddr>> {
        let first = self.next_port;
        for to in to {
            self.send(&packet(protocol, self.next_port, *to))?;
            self.next_port += 1;
        }
        let mut open = BTreeSet::new();
        self.listen(|frame| {
            let asked = answer(frame)
                .filter(|(of, _)| *of == protocol)
                .and_then(|(_, port)| to.get(usize::from(port.checked_sub(first)?)));
            open.extend(asked);
            (open.len() == to.len()).then_some(())
        })?;
        Ok(open)
    }

    /// Asks for an address with DHCP, and returns the one offered and the options.
    pub fn lease(&mut self) -> anyhow::Result<Option<(Ipv4Addr, Vec<DhcpOption>)>> {
        let everybody = (Ipv4Addr::BROADCAST, 67).into();
        let message = discover();
        self.send(&datagram(
            Ipv4Addr::UNSPECIFIED.into(),
            68,
            everybody,
            &message,
        ))?;
        self.listen(lease)
    }

    /// Asks who routes IPv6, and returns the options of the answer.
    pub fn router(&mut self) -> anyhow::Result<Option<Vec<DhcpOption>>> {
        const ALL_ROUTERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
        const SOLICITATION: [u8; 8] = [133, 0, 0, 0, 0, 0, 0, 0];
        const LINK_LOCAL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let mut frame = frame(
            LINK_LOCAL.into(),
            ALL_ROUTERS.into(),
            ICMPV6,
            SOLICITATION.into(),
            2,
        );
        frame[ETHERNET + 7] = 255; // hops, so that nobody can ask from another network
        self.send(&frame)?;
        self.listen(advertisement)
    }

    /// What `found` makes of the first frame that it wants, if one comes in time.
    fn listen<T>(
        &mut self,
        mut found: impl FnMut(&[u8]) -> Option<T>,
    ) -> anyhow::Result<Option<T>> {
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            for frame in self.receive()? {
                if let Some(found) = found(&frame) {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    pub fn send(&mut self, frame: &[u8]) -> anyhow::Result<()> {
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

/// The length of the header in front of a packet: who gets it, who sent it, and what it is.
const ETHERNET: usize = 14;

/// The first packet of a connection, or a datagram.
pub fn packet(protocol: Protocol, from: u16, to: SocketAddr) -> Vec<u8> {
    const SYN: u8 = 0x02;
    let address = match to {
        SocketAddr::V4(_) => ADDRESS.0.into(),
        SocketAddr::V6(_) => ADDRESS.1.into(),
    };
    match protocol {
        Protocol::Udp => datagram(address, from, to, b"ping"),
        Protocol::Tcp => {
            let mut segment = [from.to_be_bytes(), to.port().to_be_bytes()].concat();
            segment.resize(20, 0);
            segment[12] = 5 << 4; // the length of this header in words
            segment[13] = SYN;
            segment[14..16].copy_from_slice(&u16::MAX.to_be_bytes()); // window
            frame(address, to.ip(), protocol as u8, segment, 16)
        }
    }
}

fn datagram(address: IpAddr, from: u16, to: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let length = length(8 + payload.len());
    let numbers = [from, to.port(), length, 0];
    let mut segment = numbers.map(u16::to_be_bytes).concat();
    segment.extend(payload);
    frame(address, to.ip(), Protocol::Udp as u8, segment, 6)
}

fn length(length: usize) -> u16 {
    u16::try_from(length).unwrap_or_else(|_| unreachable!("a case sends little"))
}

/// An Ethernet frame to everybody, with a checksum put into the `segment` at that place.
pub fn frame(from: IpAddr, to: IpAddr, number: u8, mut segment: Vec<u8>, sum_at: usize) -> Vec<u8> {
    let bytes = |address: IpAddr| match address {
        IpAddr::V4(address) => address.octets().to_vec(),
        IpAddr::V6(address) => address.octets().to_vec(),
    };
    let addresses = [bytes(from), bytes(to)].concat();
    let size = length(segment.len());
    let pseudo = [&addresses[..], &[0, number], &size.to_be_bytes(), &segment].concat();
    segment[sum_at..][..2].copy_from_slice(&checksum(&pseudo));

    let (kind, mut header) = if to.is_ipv4() {
        let [high, low] = (20 + size).to_be_bytes();
        // Version 4 with a header of five words, the length of everything, 64 hops.
        let header = vec![0x45, 0, high, low, 0, 0, 0, 0, 64, number, 0, 0];
        (IPV4, header)
    } else {
        let [high, low] = size.to_be_bytes();
        (IPV6, vec![0x60, 0, 0, 0, high, low, number, 64])
    };
    header.extend(addresses);
    if to.is_ipv4() {
        let sum = checksum(&header);
        header[10..12].copy_from_slice(&sum);
    }
    [&[0xff; 6][..], &MAC, &kind, &header, &segment].concat()
}

/// The protocol of a frame, and what follows after the header of its packet.
fn content(frame: &[u8]) -> Option<(u8, &[u8])> {
    let packet = frame.get(ETHERNET..)?;
    match *frame.get(12..14)?.first_chunk()? {
        IPV4 => Some((*packet.get(9)?, packet.get(20..)?)),
        IPV6 => Some((*packet.get(6)?, packet.get(40..)?)),
        _ => None,
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The port of the guest that somebody accepted a connection from, or sent a datagram to.
fn answer(frame: &[u8]) -> Option<(Protocol, u16)> {
    const SYN_ACK: u8 = 0x12;
    let (number, segment) = content(frame)?;
    let protocol = match number {
        6 if segment.get(13) == Some(&SYN_ACK) => Protocol::Tcp,
        17 => Protocol::Udp,
        _ => return None,
    };
    Some((protocol, word(segment, 2)?))
}

/// The number of an option of DHCP or of IPv6 routers, and its content.
pub type DhcpOption = (u8, Vec<u8>);

const DHCP_HEADER: usize = 236;
const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];

fn discover() -> Vec<u8> {
    // Subnet mask, router, resolvers, host name, domain, MTU, server, list of domains, other routes.
    const WANTED: [u8; 9] = [1, 3, 6, 12, 15, 26, 54, 119, 121];
    let mut message = vec![0; DHCP_HEADER];
    message[..4].copy_from_slice(&[1, 1, 6, 0]); // a question by Ethernet
    message[28..34].copy_from_slice(&MAC);
    message.extend(DHCP_MAGIC);
    message.extend([53, 1, 1]); // a search for a server
    message.extend([55, WANTED.len() as u8]);
    message.extend(WANTED);
    message.push(255);
    message
}

fn lease(frame: &[u8]) -> Option<(Ipv4Addr, Vec<DhcpOption>)> {
    let (17, segment) = content(frame)? else {
        return None;
    };
    let message = segment.get(8..).filter(|_| word(segment, 2) == Some(68))?;
    let address: [u8; 4] = *message.get(16..)?.first_chunk()?;
    let mut rest = message.get(DHCP_HEADER + DHCP_MAGIC.len()..)?;
    let mut options = Vec::new();
    while let [number, length, tail @ ..] = rest
        && *number != 255
    {
        let (content, tail) = tail.split_at_checked(usize::from(*length))?;
        options.push((*number, content.to_vec()));
        rest = tail;
    }
    Some((address.into(), options))
}

fn advertisement(frame: &[u8]) -> Option<Vec<DhcpOption>> {
    let (ICMPV6, message @ [134, ..]) = content(frame)? else {
        return None;
    };
    let mut rest = message.get(16..)?;
    let mut options = Vec::new();
    while let [number, length, ..] = rest {
        let (option, tail) = rest.split_at_checked(8 * usize::from(*length).max(1))?;
        options.push((*number, option[2..].to_vec()));
        rest = tail;
    }
    Some(options)
}

fn checksum(bytes: &[u8]) -> [u8; 2] {
    let (words, rest) = bytes.as_chunks();
    let last = rest.first().map(|&high| [high, 0]);
    let words = words.iter().copied().chain(last).map(u16::from_be_bytes);
    let sum: u32 = words.map(u32::from).sum();
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = (sum & 0xffff) + (sum >> 16);
    let [_, _, high, low] = (!sum).to_be_bytes();
    [high, low]
}
