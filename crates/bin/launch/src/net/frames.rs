//! Reads what a guest sends, and only what passt would do something with. A guest may send anything,
//! so whatever is not exactly as expected here is nothing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Who gets the frame, who sent it, and what is in it.
const ETHERNET: usize = 14;
const ARP: u16 = 0x0806;
const IPV4: u16 = 0x0800;
const IPV6: u16 = 0x86dd;

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMPV6: u8 = 58;

const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// A question for the hardware address of a neighbour.
    Arp,
    Packet(Packet),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub from: IpAddr,
    pub to: IpAddr,
    pub content: Content,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    /// The first packet of a connection, by its sequence number.
    Connect {
        from: u16,
        to: u16,
        sequence: u32,
    },
    /// Any other packet of a connection.
    Connected {
        from: u16,
        to: u16,
    },
    Datagram {
        from: u16,
        to: u16,
    },
    Ping,
    /// A question for the hardware address of a neighbour, or for the routers.
    Discovery,
}

/// Everything that the host may have rules about for the connection that passt makes for a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub address: IpAddr,
    /// The number of the protocol, and its port if it has any.
    pub protocol: u8,
    pub port: Option<u16>,
}

impl Target {
    pub fn tcp(address: IpAddr, port: Option<u16>) -> Self {
        Self {
            address,
            protocol: TCP,
            port,
        }
    }

    pub fn udp(address: IpAddr, port: Option<u16>) -> Self {
        Self {
            address,
            protocol: UDP,
            port,
        }
    }

    pub fn ping(address: IpAddr) -> Self {
        Self {
            address,
            protocol: if address.is_ipv4() { ICMP } else { ICMPV6 },
            port: None,
        }
    }
}

impl Packet {
    pub fn target(&self) -> Target {
        match self.content {
            Content::Connect { to, .. } | Content::Connected { to, .. } => {
                Target::tcp(self.to, Some(to))
            }
            Content::Datagram { to, .. } => Target::udp(self.to, Some(to)),
            Content::Ping | Content::Discovery => Target::ping(self.to),
        }
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

impl Frame {
    pub fn read(frame: &[u8]) -> Option<Self> {
        let bytes = frame.get(ETHERNET..)?;
        match word(frame, 12)? {
            ARP => {
                // Ethernet and IPv4, with addresses of their lengths, and a question.
                const QUESTION: [u8; 8] = [0, 1, 8, 0, 6, 4, 0, 1];
                (bytes.len() >= 28 && bytes.starts_with(&QUESTION)).then_some(Self::Arp)
            }
            IPV4 => v4(bytes).map(Self::Packet),
            IPV6 => v6(bytes).map(Self::Packet),
            _ => None,
        }
    }
}

fn v4(bytes: &[u8]) -> Option<Packet> {
    const HEADER: usize = 20;
    const MAY_NOT_BE_CUT: u16 = 0x4000;
    let head: &[u8; HEADER] = bytes.first_chunk()?;
    // Version 4 without options, which nobody needs and routers drop.
    if head[0] != 0x45 {
        return None;
    }
    // The first part of a packet does not show everything, and the others do not show the ports.
    if word(head, 6)? & !MAY_NOT_BE_CUT != 0 {
        return None;
    }
    // Ethernet fills short frames up.
    let body = bytes.get(HEADER..usize::from(word(head, 2)?))?;
    let content = match head[9] {
        TCP => tcp(body)?,
        UDP => udp(body)?,
        ICMP => ping(body, 8)?,
        _ => return None,
    };
    Some(Packet {
        from: Ipv4Addr::from(*head[12..].first_chunk()?).into(),
        to: Ipv4Addr::from(*head[16..].first_chunk()?).into(),
        content,
    })
}

fn v6(bytes: &[u8]) -> Option<Packet> {
    const HEADER: usize = 40;
    let (head, body) = bytes.split_first_chunk::<HEADER>()?;
    if head[0] >> 4 != 6 || usize::from(word(head, 4)?) != body.len() {
        return None;
    }
    // Something else is another header, behind which a packet could hide from this.
    let content = match head[6] {
        TCP => tcp(body)?,
        UDP => udp(body)?,
        ICMPV6 => match body {
            [133, 0, ..] if body.len() >= 8 => Content::Discovery,
            [135, 0, ..] if body.len() >= 24 => Content::Discovery,
            _ => ping(body, 128)?,
        },
        _ => return None,
    };
    Some(Packet {
        from: Ipv6Addr::from(*head[8..].first_chunk::<16>()?).into(),
        to: Ipv6Addr::from(*head[24..].first_chunk::<16>()?).into(),
        content,
    })
}

/// passt says a word in the log about each that has none.
fn ports(body: &[u8]) -> Option<(u16, u16)> {
    let (from, to) = (word(body, 0)?, word(body, 2)?);
    (from != 0 && to != 0).then_some((from, to))
}

fn tcp(body: &[u8]) -> Option<Content> {
    let head: &[u8; 20] = body.first_chunk()?;
    let length = usize::from(head[12] >> 4) * 4;
    if length < head.len() || length > body.len() {
        return None;
    }
    let (from, to) = ports(head)?;
    Some(if head[13] & (SYN | ACK) == SYN {
        Content::Connect {
            from,
            to,
            sequence: u32::from_be_bytes(*head[4..].first_chunk()?),
        }
    } else {
        Content::Connected { from, to }
    })
}

fn udp(body: &[u8]) -> Option<Content> {
    let whole = body.len() >= 8 && usize::from(word(body, 4)?) == body.len();
    let (from, to) = ports(body)?;
    whole.then_some(Content::Datagram { from, to })
}

fn ping(body: &[u8], kind: u8) -> Option<Content> {
    (body.len() >= 8 && body.starts_with(&[kind, 0])).then_some(Content::Ping)
}

/// Appends what makes a program in the guest give up at once: that this is forbidden, and a reset
/// for a connection, because not every system ends one for the first. Each has its length in front.
pub fn refuse(frame: &[u8], packet: &Packet, out: &mut Vec<u8>) {
    // The headers of the packet and what the guest needs to find out who sent it.
    const QUOTE: usize = 68;
    let quote = frame.iter().skip(ETHERNET).take(QUOTE);
    let (number, kind) = match packet.to {
        IpAddr::V4(_) => (ICMP, [3, 13]),
        IpAddr::V6(_) => (ICMPV6, [1, 1]),
    };
    let mut message = Vec::with_capacity(8 + QUOTE);
    message.extend(kind);
    message.extend([0; 6]);
    message.extend(quote);
    answer(frame, packet, number, message, 2, out);

    if let Content::Connect { from, to, sequence } = packet.content {
        let mut reset = Vec::with_capacity(20);
        reset.extend(to.to_be_bytes());
        reset.extend(from.to_be_bytes());
        reset.extend([0; 4]);
        reset.extend(sequence.wrapping_add(1).to_be_bytes());
        reset.extend([5 << 4, RST | ACK, 0, 0, 0, 0, 0, 0]);
        answer(frame, packet, TCP, reset, 16, out);
    }
}

/// Appends the answer to a ping, which is the same message with another kind.
pub fn pong(frame: &[u8], packet: &Packet, out: &mut Vec<u8>) {
    const HEADER: usize = ETHERNET + 20;
    let end = word(frame, ETHERNET + 2).map_or(0, |length| ETHERNET + usize::from(length));
    if let (IpAddr::V4(_), Some(&[_, _, _, _, ref rest @ ..])) = (packet.to, frame.get(HEADER..end))
    {
        let message = [&[0; 4], rest].concat();
        answer(frame, packet, ICMP, message, 2, out);
    }
}

/// One frame back to who sent this one, from where it was going, with its checksum at `sum_at`.
fn answer(
    frame: &[u8],
    packet: &Packet,
    number: u8,
    mut body: Vec<u8>,
    sum_at: usize,
    out: &mut Vec<u8>,
) {
    /// passt says that this is the hardware address of everybody.
    const NEIGHBOUR: [u8; 6] = [0x9a, 0x55, 0x9a, 0x55, 0x9a, 0x55];
    const HOPS: u8 = 64;
    // Nothing here is longer than what the guest has sent.
    let short = |length: usize| u16::try_from(length).unwrap_or(u16::MAX);
    let length = short(body.len());
    let mut head = Vec::with_capacity(40);
    let mut sum = Sum::default();
    match (packet.to, packet.from) {
        (IpAddr::V4(from), IpAddr::V4(to)) => {
            head.extend([0x45, 0]);
            head.extend(short(20 + body.len()).to_be_bytes());
            head.extend([0, 0, 0x40, 0, HOPS, number, 0, 0]);
            head.extend(from.octets());
            head.extend(to.octets());
            let own = Sum::default().add(&head).finish();
            head[10..12].copy_from_slice(&own);
            if number != ICMP {
                sum = sum
                    .add(&head[12..])
                    .add(&[0, number])
                    .add(&length.to_be_bytes());
            }
        }
        (IpAddr::V6(from), IpAddr::V6(to)) => {
            head.extend([0x60, 0, 0, 0]);
            head.extend(length.to_be_bytes());
            head.extend([number, HOPS]);
            head.extend(from.octets());
            head.extend(to.octets());
            sum = sum
                .add(&head[8..])
                .add(&[0, number])
                .add(&length.to_be_bytes());
        }
        _ => return,
    }
    let sum = sum.add(&body).finish();
    body[sum_at..][..2].copy_from_slice(&sum);
    let whole = u32::from(short(ETHERNET + head.len() + body.len()));
    out.extend(whole.to_be_bytes());
    out.extend(&frame[6..12]);
    out.extend(NEIGHBOUR);
    out.extend(&frame[12..14]);
    out.extend(head);
    out.extend(body);
}

/// The checksum of the internet protocols, over parts of even length except for the last.
#[derive(Default)]
struct Sum(u32);

impl Sum {
    fn add(self, bytes: &[u8]) -> Self {
        let (words, rest) = bytes.as_chunks();
        let last = rest.first().map(|&high| [high, 0]);
        let words = words.iter().copied().chain(last).map(u16::from_be_bytes);
        Self(self.0 + words.map(u32::from).sum::<u32>())
    }

    fn finish(self) -> [u8; 2] {
        let sum = (self.0 & 0xffff) + (self.0 >> 16);
        let sum = (sum & 0xffff) + (sum >> 16);
        let [_, _, high, low] = (!sum).to_be_bytes();
        [high, low]
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    pub const SYN_ONLY: u8 = SYN;
    pub const ACK_ONLY: u8 = ACK;

    /// A packet of a guest without the checksums, which nobody here looks at.
    pub fn frame(from: IpAddr, to: IpAddr, number: u8, body: &[u8]) -> Vec<u8> {
        let length = u16::try_from(body.len()).unwrap();
        let mut frame = vec![7; 12];
        match (from, to) {
            (IpAddr::V4(from), IpAddr::V4(to)) => {
                frame.extend(IPV4.to_be_bytes());
                frame.extend([0x45, 0]);
                frame.extend((20 + length).to_be_bytes());
                frame.extend([0, 0, 0x40, 0, 64, number, 0, 0]);
                frame.extend(from.octets());
                frame.extend(to.octets());
            }
            (IpAddr::V6(from), IpAddr::V6(to)) => {
                frame.extend(IPV6.to_be_bytes());
                frame.extend([0x60, 0, 0, 0]);
                frame.extend(length.to_be_bytes());
                frame.extend([number, 64]);
                frame.extend(from.octets());
                frame.extend(to.octets());
            }
            _ => unreachable!("both are of one family"),
        }
        frame.extend(body);
        frame
    }

    pub fn segment(from: u16, to: u16, flags: u8) -> Vec<u8> {
        let mut body = [from.to_be_bytes(), to.to_be_bytes()].concat();
        body.extend([0, 0, 1, 0, 0, 0, 0, 0, 5 << 4, flags, 0, 0, 0, 0, 0, 0]);
        body
    }

    pub fn datagram(from: u16, to: u16) -> Vec<u8> {
        [from, to, 12, 0, 7, 7].map(u16::to_be_bytes).concat()
    }

    pub fn ping(to: IpAddr) -> (u8, Vec<u8>) {
        let (number, kind) = if to.is_ipv4() {
            (ICMP, 8)
        } else {
            (ICMPV6, 128)
        };
        (number, vec![kind, 0, 0, 0, 0, 1, 0, 1])
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    fn addresses(v6: bool) -> (IpAddr, IpAddr) {
        let (from, to) = if v6 {
            ("2001:db8::2", "2001:db8::9")
        } else {
            ("10.0.2.15", "192.0.2.9")
        };
        (from.parse().unwrap(), to.parse().unwrap())
    }

    fn read(frame: &[u8]) -> Option<Content> {
        match Frame::read(frame)? {
            Frame::Packet(packet) => Some(packet.content),
            Frame::Arp => None,
        }
    }

    #[test]
    fn what_a_guest_sends_every_day_is_understood() {
        for v6 in [false, true] {
            let (from, to) = addresses(v6);
            let frame = |number, body: &[u8]| testing::frame(from, to, number, body);
            let connect = Content::Connect {
                from: 5000,
                to: 443,
                sequence: 256,
            };
            let mut padded = frame(TCP, &segment(5000, 443, SYN));
            assert_eq!(read(&padded), Some(connect));
            padded.extend([0; 6]);
            assert_eq!(read(&padded), (!v6).then_some(connect));
            let connected = Some(Content::Connected {
                from: 5000,
                to: 443,
            });
            assert_eq!(read(&frame(TCP, &segment(5000, 443, ACK))), connected);
            assert_eq!(read(&frame(TCP, &segment(5000, 443, SYN | ACK))), connected);
            let sent = Content::Datagram { from: 68, to: 67 };
            assert_eq!(read(&frame(UDP, &datagram(68, 67))), Some(sent));
            let (number, body) = testing::ping(to);
            assert_eq!(read(&frame(number, &body)), Some(Content::Ping));
        }
        let mut arp = vec![7; 12];
        arp.extend([8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
        arp.extend([0; 20]);
        assert_eq!(Frame::read(&arp), Some(Frame::Arp));
        arp[21] = 2;
        assert_eq!(Frame::read(&arp), None, "only passt answers");
    }

    #[test]
    fn a_packet_that_hides_something_is_nothing() {
        let (from, to) = addresses(false);
        let whole = frame(from, to, TCP, &segment(5000, 443, ACK));
        for (at, byte) in [
            (12, 0x81),              // a tag for a virtual network in front of the packet
            (ETHERNET, 0x65),        // another version
            (ETHERNET, 0x46),        // options, so that the ports are elsewhere
            (ETHERNET + 3, 39),      // no space for the ports
            (ETHERNET + 6, 0x20),    // the first part of a packet
            (ETHERNET + 7, 1),       // another part
            (ETHERNET + 9, 47),      // a tunnel
            (ETHERNET + 32, 4 << 4), // a header without all its fields
            (ETHERNET + 32, 6 << 4), // a header that is longer than the packet
        ] {
            let mut frame = whole.clone();
            frame[at] = byte;
            assert_eq!(Frame::read(&frame), None, "{at}: {byte}");
        }
        let (from, to) = addresses(true);
        for extension in [0, 43, 44, 60] {
            let mut body = vec![TCP, 0, 0, 0, 0, 0, 0, 0];
            body.extend(segment(5000, 443, SYN));
            assert_eq!(Frame::read(&frame(from, to, extension, &body)), None);
        }
        for (one, other) in [(0, 443), (5000, 0)] {
            for (number, body) in [
                (TCP, segment(one, other, SYN)),
                (TCP, segment(one, other, ACK)),
                (UDP, datagram(one, other)),
            ] {
                assert_eq!(Frame::read(&frame(from, to, number, &body)), None);
            }
        }
    }

    /// The parts of one answer: addresses, protocol and body, after a look at the checksums.
    fn answers(mut out: &[u8]) -> Vec<(IpAddr, IpAddr, u8, Vec<u8>)> {
        let mut answers = Vec::new();
        while let Some((length, rest)) = out.split_first_chunk() {
            let (frame, rest) = rest.split_at(u32::from_be_bytes(*length).try_into().unwrap());
            out = rest;
            assert_eq!(frame[..6], [7; 6]);
            let packet = &frame[ETHERNET..];
            let (from, to, number, body, sum): (IpAddr, IpAddr, _, _, _) = if frame[12] == 8 {
                assert_eq!(Sum::default().add(&packet[..20]).finish(), [0, 0]);
                assert_eq!(usize::from(word(packet, 2).unwrap()), packet.len());
                let addresses = if packet[9] == ICMP {
                    &[][..]
                } else {
                    &packet[12..20]
                };
                (
                    <[u8; 4]>::try_from(&packet[12..16]).unwrap().into(),
                    <[u8; 4]>::try_from(&packet[16..20]).unwrap().into(),
                    packet[9],
                    &packet[20..],
                    Sum::default().add(addresses),
                )
            } else {
                assert_eq!(usize::from(word(packet, 4).unwrap()), packet.len() - 40);
                (
                    <[u8; 16]>::try_from(&packet[8..24]).unwrap().into(),
                    <[u8; 16]>::try_from(&packet[24..40]).unwrap().into(),
                    packet[6],
                    &packet[40..],
                    Sum::default().add(&packet[8..40]),
                )
            };
            let mut sum = sum.add(body);
            if number != ICMP {
                let length = u16::try_from(body.len()).unwrap();
                sum = sum.add(&[0, number]).add(&length.to_be_bytes());
            }
            assert_eq!(sum.finish(), [0, 0]);
            answers.push((from, to, number, body.to_vec()));
        }
        answers
    }

    #[test]
    fn a_ping_comes_back_as_it_was() {
        let (from, to) = addresses(false);
        let message = [&[8, 0, 0xab, 0xcd, 0, 1, 0, 1][..], &[5; 1401]].concat();
        let mut frame = frame(from, to, ICMP, &message);
        frame.extend([9; 6]);
        let Some(Frame::Packet(packet)) = Frame::read(&frame) else {
            panic!("no packet");
        };
        let mut out = Vec::new();
        pong(&frame, &packet, &mut out);
        let answers = answers(&out);
        let [(first, second, ICMP, answer)] = &answers[..] else {
            panic!("{answers:?}");
        };
        assert_eq!((*first, *second), (to, from));
        assert_eq!((&answer[..2], &answer[4..]), (&[0, 0][..], &message[4..]));
    }

    #[test]
    fn whoever_is_refused_hears_why_and_gives_up() {
        for v6 in [false, true] {
            let (from, to) = addresses(v6);
            let frame = frame(from, to, TCP, &segment(5000, 443, SYN));
            let Some(Frame::Packet(packet)) = Frame::read(&frame) else {
                panic!("no packet");
            };
            let mut out = Vec::new();
            refuse(&frame, &packet, &mut out);
            let answers = answers(&out);
            let [(first, second, number, forbidden), (.., TCP, reset)] = &answers[..] else {
                panic!("{answers:?}");
            };
            assert_eq!((*first, *second), (to, from));
            let expected = if v6 {
                (ICMPV6, [1, 1])
            } else {
                (ICMP, [3, 13])
            };
            assert_eq!((*number, [forbidden[0], forbidden[1]]), expected);
            assert_eq!(forbidden[8..], frame[ETHERNET..]);
            assert_eq!(reset[..4], [443u16, 5000].map(u16::to_be_bytes).concat());
            assert_eq!(reset[8..12], 257u32.to_be_bytes());
            assert_eq!(reset[13], RST | ACK);
        }
    }
}
