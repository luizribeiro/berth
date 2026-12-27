//! A guest that is this process, because the kernel of a real one refuses to send some of these
//! packets.

use std::{
    collections::{BTreeMap, BTreeSet},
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

const IPV4: &[u8] = &[0x08, 0x00];
const IPV6: &[u8] = &[0x86, 0xdd];
const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMPV6: u8 = 58;

const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
    Ping,
}

/// What came back for a packet of the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    Reset,
    /// Somebody on the way says that it is forbidden.
    Forbidden,
}

/// A connection that the guest has opened.
pub struct Connection {
    port: u16,
    to: SocketAddr,
    sent: u32,
    received: u32,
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
        let answers = self.ask(protocol, to)?.into_iter();
        let open = answers.filter(|(_, answers)| answers.contains(&Answer::Yes));
        Ok(open.map(|(service, _)| service).collect())
    }

    /// What comes back from each of these, which is nothing after a while.
    pub fn ask(
        &mut self,
        protocol: Protocol,
        to: &[SocketAddr],
    ) -> anyhow::Result<BTreeMap<SocketAddr, Vec<Answer>>> {
        let first = self.next_port;
        for to in to {
            self.send(&packet(protocol, self.next_port, *to))?;
            self.next_port += 1;
        }
        let mut answers: BTreeMap<_, _> = to.iter().map(|to| (*to, Vec::new())).collect();
        self.listen(|frame| {
            let (of, answer, port) = answer(frame)?;
            let asked = to.get(usize::from(port.checked_sub(first)?))?;
            if of == protocol {
                answers.entry(*asked).or_default().push(answer);
            }
            let is_over = |answers: &Vec<Answer>| match answers.last() {
                Some(Answer::Forbidden) => protocol != Protocol::Tcp,
                Some(Answer::Yes | Answer::Reset) => true,
                None => false,
            };
            answers.values().all(is_over).then_some(())
        })?;
        Ok(answers)
    }

    /// Answers the next one who calls this port of the guest, and returns who that is.
    pub fn answer(&mut self, protocol: Protocol, port: u16) -> anyhow::Result<Option<SocketAddr>> {
        const PONG: &[u8] = b"pong";
        let called = self
            .listen(|frame| call(frame).filter(|(of, _, to, _)| (*of, *to) == (protocol, port)))?;
        let Some((_, caller, _, sequence)) = called else {
            return Ok(None);
        };
        if protocol == Protocol::Udp {
            self.send(&datagram(own(caller), port, caller, PONG))?;
            return Ok(Some(caller));
        }
        let received = sequence.wrapping_add(1);
        self.send(&segment(port, caller, SYN | ACK, (0, received), b""))?;
        let connected = self.listen(|frame| {
            let (TCP, segment) = content(frame)? else {
                return None;
            };
            let ports = (word(segment, 0)?, word(segment, 2)?);
            let flags = segment[13] & (SYN | ACK | RST);
            (ports == (caller.port(), port) && flags == ACK).then_some(caller)
        })?;
        self.send(&segment(port, caller, ACK, (1, received), PONG))?;
        Ok(connected)
    }

    /// Opens a connection and leaves it open.
    pub fn open(&mut self, to: SocketAddr) -> anyhow::Result<Connection> {
        let port = self.next_port;
        self.next_port += 1;
        self.send(&segment(port, to, SYN, (0, 0), b""))?;
        let received = self.listen(|frame| {
            let segment = from(frame, to, port)?;
            let is_yes = segment[13] & (SYN | ACK | RST) == SYN | ACK;
            is_yes.then_some(u32::from_be_bytes(*segment[4..].first_chunk()?))
        })?;
        let received = received.context("no connection")?.wrapping_add(1);
        self.send(&segment(port, to, ACK, (1, received), b""))?;
        Ok(Connection {
            port,
            to,
            sent: 1,
            received,
        })
    }

    /// Whether the other end of a connection takes a few more bytes.
    pub fn is_heard(&mut self, connection: &mut Connection) -> anyhow::Result<bool> {
        const MORE: &[u8] = b"more";
        let Connection {
            port,
            to,
            sent,
            received,
        } = *connection;
        self.send(&segment(port, to, ACK, (sent, received), MORE))?;
        connection.sent += u32::from(length(MORE.len()));
        let heard = self.listen(|frame| {
            let acknowledged = u32::from_be_bytes(*from(frame, to, port)?[8..].first_chunk()?);
            (acknowledged == connection.sent).then_some(())
        })?;
        Ok(heard.is_some())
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
        loop {
            while let Some(frame) = self.frame() {
                if let Some(found) = found(&frame) {
                    return Ok(Some(found));
                }
            }
            if start.elapsed() > PATIENCE {
                return Ok(None);
            }
            self.receive()?;
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> anyhow::Result<()> {
        let length = u32::try_from(frame.len())?;
        self.socket.write_all(&length.to_be_bytes())?;
        Ok(self.socket.write_all(frame)?)
    }

    /// Waits for a moment.
    fn receive(&mut self) -> anyhow::Result<()> {
        let mut buffer = [0; 4096];
        match self.socket.read(&mut buffer) {
            Ok(0) => bail!("passt hung up"),
            Ok(count) => self.received.extend(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("passt hung up"),
        }
        Ok(())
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
    let address = own(to);
    match protocol {
        Protocol::Udp => datagram(address, from, to, b"ping"),
        Protocol::Tcp => segment(from, to, SYN, (0, 0), b""),
        Protocol::Ping => {
            let (number, kind) = if to.is_ipv4() {
                (ICMP, 8)
            } else {
                (ICMPV6, 128)
            };
            let mut message = vec![kind, 0, 0, 0];
            message.extend(from.to_be_bytes());
            message.extend([0, 1]);
            frame(address, to.ip(), number, message, 2)
        }
    }
}

/// The address from which the guest speaks to this one.
fn own(to: SocketAddr) -> IpAddr {
    if to.is_ipv4() {
        ADDRESS.0.into()
    } else {
        ADDRESS.1.into()
    }
}

fn segment(
    from: u16,
    to: SocketAddr,
    flags: u8,
    (sent, received): (u32, u32),
    payload: &[u8],
) -> Vec<u8> {
    let mut segment = [from.to_be_bytes(), to.port().to_be_bytes()].concat();
    segment.extend(sent.to_be_bytes());
    segment.extend(received.to_be_bytes());
    segment.extend([5 << 4, flags]); // the length of this header in words
    segment.extend(u16::MAX.to_be_bytes()); // window
    segment.extend([0; 4]);
    segment.extend(payload);
    frame(own(to), to.ip(), TCP, segment, 16)
}

fn datagram(address: IpAddr, from: u16, to: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let length = length(8 + payload.len());
    let numbers = [from, to.port(), length, 0];
    let mut segment = numbers.map(u16::to_be_bytes).concat();
    segment.extend(payload);
    frame(address, to.ip(), UDP, segment, 6)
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
    let sum = if number == ICMP {
        checksum(&segment)
    } else {
        checksum(&[&addresses[..], &[0, number], &size.to_be_bytes(), &segment].concat())
    };
    segment[sum_at..][..2].copy_from_slice(&sum);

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
    [&[0xff; 6][..], &MAC, kind, &header, &segment].concat()
}

/// The protocol of a frame, and what follows after the header of its packet.
fn content(frame: &[u8]) -> Option<(u8, &[u8])> {
    inside(frame.get(12..14)?, frame.get(ETHERNET..)?)
}

fn inside<'a>(kind: &[u8], packet: &'a [u8]) -> Option<(u8, &'a [u8])> {
    match kind {
        IPV4 => Some((*packet.get(9)?, packet.get(20..)?)),
        IPV6 => Some((*packet.get(6)?, packet.get(40..)?)),
        _ => None,
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// What a frame says, and to which port of the guest.
fn answer(frame: &[u8]) -> Option<(Protocol, Answer, u16)> {
    let (number, body) = content(frame)?;
    Some(match (number, body) {
        (TCP, _) => {
            let answer = match body.get(13)? & (SYN | RST | ACK) {
                flags if flags & RST != 0 => Answer::Reset,
                flags if flags == SYN | ACK => Answer::Yes,
                _ => return None,
            };
            (Protocol::Tcp, answer, word(body, 2)?)
        }
        (UDP, _) => (Protocol::Udp, Answer::Yes, word(body, 2)?),
        (ICMP, [0, ..]) | (ICMPV6, [129, ..]) => (Protocol::Ping, Answer::Yes, word(body, 4)?),
        // With the start of what the guest sent.
        (ICMP, [3, 13, ..]) | (ICMPV6, [1, 1, ..]) => {
            let (number, sent) = inside(&frame[12..14], body.get(8..)?)?;
            let (protocol, port) = match number {
                TCP => (Protocol::Tcp, word(sent, 0)?),
                UDP => (Protocol::Udp, word(sent, 0)?),
                _ => (Protocol::Ping, word(sent, 4)?),
            };
            (protocol, Answer::Forbidden, port)
        }
        _ => return None,
    })
}

/// The segment in a frame if it comes from there and is for this port of the guest.
fn from(frame: &[u8], from: SocketAddr, port: u16) -> Option<&[u8]> {
    let (TCP, segment) = content(frame)? else {
        return None;
    };
    let ports = (word(segment, 0)?, word(segment, 2)?);
    (segment.len() >= 20 && ports == (from.port(), port)).then_some(segment)
}

/// Who sends a datagram or opens a connection, to which port, and with which sequence number.
fn call(frame: &[u8]) -> Option<(Protocol, SocketAddr, u16, u32)> {
    let (number, body) = content(frame)?;
    let packet = &frame[ETHERNET..];
    let address: IpAddr = if &frame[12..14] == IPV4 {
        IpAddr::from(*packet[12..].first_chunk::<4>()?)
    } else {
        IpAddr::from(*packet[8..].first_chunk::<16>()?)
    };
    let caller = SocketAddr::new(address, word(body, 0)?);
    let (protocol, sequence) = match number {
        TCP if body.get(13)? & (SYN | ACK) == SYN => {
            (Protocol::Tcp, u32::from_be_bytes(*body[4..].first_chunk()?))
        }
        UDP => (Protocol::Udp, 0),
        _ => return None,
    };
    Some((protocol, caller, word(body, 2)?, sequence))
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
    let (UDP, segment) = content(frame)? else {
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
