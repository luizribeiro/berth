//! Asks the kernel where an address leads, by the same routes that passt's own connection will take.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::OwnedFd,
    time::Duration,
};

use rustix::{
    io::{self, Errno},
    net::{
        AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, bind,
        netlink::SocketAddrNetlink,
        recv, send, socket_with,
        sockopt::{Timeout, set_socket_timeout},
    },
};

use super::{
    frames::Target,
    judge::Places,
    place::{Number, Place, number},
};

/// Links, and the addresses, routes and rules of both families, and what routes share.
const CHANGES: u32 = 1 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 8 | 1 << 10 | 1 << 18 | 1 << 31;
/// The kernel answers while it is being asked.
const PATIENCE: Duration = Duration::from_secs(2);
/// A guest decides how many addresses there are.
const REMEMBERED: usize = 4096;
/// Larger than any message of the kernel about routes.
const ROOM: usize = 32 << 10;

const HEADER: usize = 16;
const REQUEST: u16 = 1;
const DUMP: u16 = 0x300;
const MULTI: u16 = 2;
const ERROR: u16 = 2;
const DONE: u16 = 3;
const NEW_ADDRESS: u16 = 20;
const GET_ADDRESS: u16 = 22;
const NEW_LINK: u16 = 16;
const GET_LINK: u16 = 18;
const NEW_ROUTE: u16 = 24;
const GET_ROUTE: u16 = 26;

const INET: u8 = 2;
const INET6: u8 = 10;
const UNICAST: u8 = 1;
const MAIN_TABLE: u32 = 254;
/// The answer is the entry of the table, and not only the way to the address. It also says in which
/// table that is, which the kernel leaves out for IPv4 unless somebody asks.
const FIB_MATCH_AND_TABLE: u32 = 0x2000 | 0x1000;

pub struct Routes {
    questions: OwnedFd,
    changes: OwnedFd,
    sequence: u32,
    host: Option<Host>,
    known: HashMap<Target, Place>,
}

/// What does not depend on the address.
struct Host {
    uplinks: Vec<Uplink>,
    /// The start of its own public addresses. One owner has at most a network of this size.
    sites: Vec<[u16; 3]>,
}

/// An interface that leads to the internet.
struct Uplink {
    link: u32,
    /// The other address family may lead elsewhere from there.
    family: u8,
    /// Whether there are other computers right at it, as in a LAN. A VPN has only its other end, and what
    /// lies behind that is no network of this place.
    has_neighbours: bool,
}

fn socket(groups: u32) -> io::Result<OwnedFd> {
    let flags = SocketFlags::CLOEXEC;
    // Protocol 0 of netlink is about routes.
    let socket = socket_with(AddressFamily::NETLINK, SocketType::RAW, flags, None)?;
    bind(&socket, &SocketAddrNetlink::new(0, groups))?;
    Ok(socket)
}

impl Routes {
    pub fn new() -> io::Result<Self> {
        let questions = socket(0)?;
        set_socket_timeout(&questions, Timeout::Recv, Some(PATIENCE))?;
        Ok(Self {
            questions,
            changes: socket(CHANGES)?,
            sequence: 0,
            host: None,
            known: HashMap::new(),
        })
    }

    fn look_up(&mut self, target: Target) -> io::Result<Place> {
        let address = target.address;
        let private = match number(address) {
            Number::At(place) => return Ok(place),
            Number::Private => true,
            Number::Public => false,
        };
        let route = self.route(target)?;
        let host = match self.host.take() {
            Some(host) => host,
            None => self.host()?,
        };
        let host = self.host.insert(host);
        let is_near = private || host.is_at_home(address);
        Ok(host.end_of(&route, is_near))
    }

    fn route(&mut self, target: Target) -> io::Result<Route> {
        const DESTINATION: u16 = 1;
        const PROTOCOL: u16 = 27;
        const PORT: u16 = 29;
        let (family, bits, address) = match target.address {
            IpAddr::V4(address) => (INET, 32, address.octets().to_vec()),
            IpAddr::V6(address) => (INET6, 128, address.octets().to_vec()),
        };
        let mut question = vec![family, bits, 0, 0, 0, 0, 0, 0];
        question.extend(FIB_MATCH_AND_TABLE.to_ne_bytes());
        attribute(DESTINATION, &address, &mut question);
        // A rule of the host can be for one protocol or port only.
        attribute(PROTOCOL, &[target.protocol], &mut question);
        if let Some(port) = target.port {
            attribute(PORT, &port.to_be_bytes(), &mut question);
        }
        let mut route = None;
        self.ask(GET_ROUTE, REQUEST, &question, |kind, message| {
            if kind == NEW_ROUTE {
                route = Route::read(message);
            }
        })?;
        route.ok_or(Errno::NETUNREACH)
    }

    fn host(&mut self) -> io::Result<Host> {
        // Nobody has these, so they show what happens to an address that no route is meant for.
        const NOBODY: [(u8, IpAddr); 2] = [
            (INET, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            (
                INET6,
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            ),
        ];
        let (mut leading_out, mut sites) = (Vec::new(), Vec::new());
        for (family, nobody) in NOBODY {
            // A VPN may take what goes to the internet away from the main table, and leave it there.
            // It may do so for some protocols only. What a rule for a single port leads to stays closed.
            let mut tables = vec![MAIN_TABLE];
            for target in [
                Target::tcp(nobody, None),
                Target::udp(nobody, None),
                Target::ping(nobody),
            ] {
                tables.extend(self.route(target).ok().map(|route| route.table));
            }
            let question = [family, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            self.ask(GET_ROUTE, REQUEST | DUMP, &question, |kind, message| {
                let route = (kind == NEW_ROUTE).then(|| Route::read(message)).flatten();
                let route = route.filter(|route| route.kind == UNICAST && route.leads_out());
                if let Some(route) = route.filter(|route| tables.contains(&route.table)) {
                    leading_out.extend(route.links.into_iter().map(|link| (family, link)));
                }
            })?;
        }
        leading_out.sort_unstable();
        leading_out.dedup();
        let mut uplinks = Vec::new();
        for (family, link) in leading_out {
            uplinks.push(Uplink {
                link,
                family,
                has_neighbours: self.has_neighbours(link)?,
            });
        }
        let question = [INET6, 0, 0, 0, 0, 0, 0, 0];
        self.ask(GET_ADDRESS, REQUEST | DUMP, &question, |kind, message| {
            let address = (kind == NEW_ADDRESS)
                .then(|| own_address(message))
                .flatten();
            let address = address.filter(|&address| number(address.into()) == Number::Public);
            sites.extend(address.map(site));
        })?;
        Ok(Host { uplinks, sites })
    }

    fn has_neighbours(&mut self, link: u32) -> io::Result<bool> {
        let mut question = [0; 16];
        question[4..8].copy_from_slice(&link.to_ne_bytes());
        let mut has_neighbours = false;
        self.ask(GET_LINK, REQUEST, &question, |answer, message| {
            has_neighbours |= answer == NEW_LINK && is_of_a_lan(message);
        })?;
        Ok(has_neighbours)
    }

    fn ask(
        &mut self,
        kind: u16,
        flags: u16,
        question: &[u8],
        mut each: impl FnMut(u16, &[u8]),
    ) -> io::Result<()> {
        self.sequence = self.sequence.wrapping_add(1);
        let length = u32::try_from(HEADER + question.len()).map_err(|_| Errno::MSGSIZE)?;
        let mut request = length.to_ne_bytes().to_vec();
        request.extend(kind.to_ne_bytes());
        request.extend(flags.to_ne_bytes());
        request.extend(self.sequence.to_ne_bytes());
        request.extend([0; 4]);
        request.extend(question);
        send(&self.questions, &request, SendFlags::empty())?;
        let mut buffer = vec![0; ROOM];
        loop {
            let (count, whole) = recv(&self.questions, &mut buffer[..], RecvFlags::TRUNC)?;
            if whole > count {
                return Err(Errno::MSGSIZE);
            }
            for message in Message::all(&buffer[..count]) {
                // Whoever gave up on an answer may still get it.
                if message.sequence != self.sequence {
                    continue;
                }
                match message.kind {
                    ERROR => {
                        let code = message
                            .body
                            .first_chunk()
                            .map(|code| i32::from_ne_bytes(*code));
                        return match code {
                            Some(0) => Ok(()),
                            Some(code) => Err(Errno::from_raw_os_error(code.saturating_neg())),
                            None => Err(Errno::BADMSG),
                        };
                    }
                    DONE => return Ok(()),
                    kind => each(kind, message.body),
                }
                if message.flags & MULTI == 0 {
                    return Ok(());
                }
            }
        }
    }
}

impl Places for Routes {
    fn refresh(&mut self) {
        loop {
            // What a message says does not matter, so it may be cut.
            match recv(&self.changes, &mut [0; 1], RecvFlags::DONTWAIT) {
                Err(Errno::AGAIN) => return,
                Ok(_) => {}
                // Some messages were lost.
                Err(_) => {
                    self.forget();
                    return;
                }
            }
            self.forget();
        }
    }

    fn place(&mut self, target: Target) -> Place {
        if let Some(place) = self.known.get(&target) {
            return *place;
        }
        // No way there is asked for again each time, as is one that the kernel did not tell.
        let Ok(place) = self.look_up(target) else {
            return Place::Nowhere;
        };
        if self.known.len() >= REMEMBERED {
            self.known.clear();
        }
        self.known.insert(target, place);
        place
    }
}

impl Routes {
    fn forget(&mut self) {
        self.known.clear();
        self.host = None;
    }
}

impl Host {
    /// Where a route ends that leads to a public address, or to one that is near its start.
    fn end_of(&self, route: &Route, is_near: bool) -> Place {
        let uplink = |link: &u32| {
            let mut uplinks = self.uplinks.iter();
            uplinks.find(|uplink| (uplink.link, uplink.family) == (*link, route.family))
        };
        let uplinks: Option<Vec<_>> = route.links.iter().map(uplink).collect();
        let Some(uplinks) = uplinks.filter(|all| !all.is_empty() && route.kind == UNICAST) else {
            return Place::Host;
        };
        let has_neighbours = uplinks.iter().all(|uplink| uplink.has_neighbours);
        match (is_near, has_neighbours) {
            (true, false) => Place::Host,
            (true, true) => Place::Lan,
            // A public network of the neighbours.
            (false, true) if !route.is_default() => Place::Lan,
            (false, _) => Place::Internet,
        }
    }

    fn is_at_home(&self, address: IpAddr) -> bool {
        matches!(address, IpAddr::V6(address) if self.sites.contains(&site(address)))
    }
}

fn site(address: Ipv6Addr) -> [u16; 3] {
    let [first, second, third, ..] = address.segments();
    [first, second, third]
}

/// Whether the interface that this message describes is one of a network of computers at one place.
fn is_of_a_lan(message: &[u8]) -> bool {
    const ETHERNET: u16 = 1;
    const INFINIBAND: u16 = 32;
    const ABOUT: u16 = 18;
    const KIND: u16 = 1;
    // They carry Ethernet to somewhere else, as OpenVPN and ZeroTier do.
    const TUNNELS: [&[u8]; 7] = [
        b"tun",
        b"vxlan",
        b"geneve",
        b"gretap",
        b"ip6gretap",
        b"erspan",
        b"ip6erspan",
    ];
    let (Some(&[low, high]), Some(attributes)) = (message.get(2..4), message.get(16..)) else {
        return false;
    };
    let mut about = Attribute::all(attributes).filter(|attribute| attribute.kind == ABOUT);
    let kind = about.next().and_then(|about| {
        let kind = Attribute::all(about.value).find(|attribute| attribute.kind == KIND)?;
        kind.value.split(|&byte| byte == 0).next()
    });
    matches!(u16::from_ne_bytes([low, high]), ETHERNET | INFINIBAND)
        && !kind.is_some_and(|kind| TUNNELS.contains(&kind))
}

fn own_address(message: &[u8]) -> Option<Ipv6Addr> {
    const ADDRESS: u16 = 1;
    let mut attributes = Attribute::all(message.get(8..)?);
    let address = attributes.find(|attribute| attribute.kind == ADDRESS)?;
    Some(<[u8; 16]>::try_from(address.value).ok()?.into())
}

#[derive(Debug, PartialEq, Eq)]
struct Route {
    family: u8,
    /// How many bits of the address the entry of the table looks at.
    prefix: u8,
    table: u32,
    kind: u8,
    links: Vec<u32>,
}

impl Route {
    fn read(message: &[u8]) -> Option<Self> {
        const LINK: u16 = 4;
        const HOPS: u16 = 9;
        const TABLE: u16 = 15;
        let &[
            family,
            prefix,
            _,
            _,
            table,
            _,
            _,
            kind,
            _,
            _,
            _,
            _,
            ref rest @ ..,
        ] = message
        else {
            return None;
        };
        let number = |bytes: &[u8]| Some(u32::from_ne_bytes(*bytes.first_chunk()?));
        let mut route = Self {
            family,
            prefix,
            table: table.into(),
            kind,
            links: Vec::new(),
        };
        for Attribute { kind, value } in Attribute::all(rest) {
            match kind {
                LINK => route.links.push(number(value)?),
                TABLE => route.table = number(value)?,
                HOPS => {
                    let mut hops = value;
                    while let Some(hop) = hops.first_chunk::<8>() {
                        route.links.push(number(&hop[4..])?);
                        let length = usize::from(u16::from_ne_bytes([hop[0], hop[1]]));
                        hops = after(hops, length.max(hop.len()));
                    }
                }
                _ => {}
            }
        }
        Some(route)
    }

    /// Whether it is for everything that no other route is for. Some VPNs replace the one that is by
    /// its parts, and some hosts have one for all addresses of IPv6 that are given out.
    fn is_default(&self) -> bool {
        self.prefix <= if self.family == INET { 1 } else { 4 }
    }

    /// Whether so much goes there that it must be the internet. A VPN that leaves private networks alone
    /// has many routes in place of a default one, and three of these are for an eighth of all addresses
    /// or more.
    fn leads_out(&self) -> bool {
        self.prefix <= if self.family == INET { 3 } else { 4 }
    }
}

fn attribute(kind: u16, value: &[u8], out: &mut Vec<u8>) {
    // None of these is longer than an address.
    let length = u16::try_from(4 + value.len()).unwrap_or(u16::MAX);
    out.extend(length.to_ne_bytes());
    out.extend(kind.to_ne_bytes());
    out.extend(value);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// The kernel starts each part at a multiple of four bytes.
fn after(bytes: &[u8], length: usize) -> &[u8] {
    bytes.get(length.next_multiple_of(4)..).unwrap_or_default()
}

struct Message<'a> {
    kind: u16,
    flags: u16,
    sequence: u32,
    body: &'a [u8],
}

impl<'a> Message<'a> {
    fn all(mut bytes: &'a [u8]) -> impl Iterator<Item = Self> {
        std::iter::from_fn(move || {
            let &[a, b, c, d, k0, k1, f0, f1, s0, s1, s2, s3, ..] = bytes else {
                return None;
            };
            let length = usize::try_from(u32::from_ne_bytes([a, b, c, d])).ok()?;
            let body = bytes.get(HEADER..length)?;
            bytes = after(bytes, length);
            Some(Self {
                kind: u16::from_ne_bytes([k0, k1]),
                flags: u16::from_ne_bytes([f0, f1]),
                sequence: u32::from_ne_bytes([s0, s1, s2, s3]),
                body,
            })
        })
    }
}

struct Attribute<'a> {
    kind: u16,
    value: &'a [u8],
}

impl<'a> Attribute<'a> {
    fn all(mut bytes: &'a [u8]) -> impl Iterator<Item = Self> {
        /// The other two bits say how the value is written.
        const KIND: u16 = 0x3fff;
        std::iter::from_fn(move || {
            let &[l0, l1, k0, k1, ..] = bytes else {
                return None;
            };
            let length = usize::from(u16::from_ne_bytes([l0, l1]));
            let value = bytes.get(4..length)?;
            bytes = after(bytes, length);
            let kind = u16::from_ne_bytes([k0, k1]) & KIND;
            Some(Self { kind, value })
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn attribute(kind: u16, value: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        super::attribute(kind, value, &mut bytes);
        bytes
    }

    #[test]
    fn a_tunnel_that_looks_like_ethernet_is_no_lan() {
        let link = |hardware: u16, kind: &[u8]| {
            let mut message = vec![0; 16];
            message[2..4].copy_from_slice(&hardware.to_ne_bytes());
            message.extend(attribute(3, b"name\0"));
            if !kind.is_empty() {
                message.extend(attribute(18, &attribute(1, kind)));
            }
            message
        };
        for (hardware, kind, expected) in [
            (1, &b""[..], true),
            (32, b"", true),
            (1, b"bridge\0", true),
            (1, b"veth\0", true),
            (1, b"tun\0", false),
            (1, b"vxlan\0", false),
            (1, b"ip6erspan\0", false),
            // WireGuard, PPP, and what is no message at all.
            (0xfffe, b"wireguard\0", false),
            (512, b"ppp\0", false),
        ] {
            let found = is_of_a_lan(&link(hardware, kind));
            assert_eq!(found, expected, "{hardware} {}", kind.escape_ascii());
        }
        assert!(!is_of_a_lan(&[]));
    }

    #[test]
    fn a_route_has_the_links_of_all_its_hops() {
        let head = [INET, 1, 0, 0, 252, 0, 0, UNICAST, 0, 0, 0, 0];
        let hop = |link: u32| [&[16, 0, 0, 0][..], &link.to_ne_bytes(), &[0; 8]].concat();
        let hops = attribute(9, &[hop(3), hop(7)].concat());
        let message = [&head[..], &attribute(15, &51820u32.to_ne_bytes()), &hops].concat();
        let route = Route::read(&message).unwrap();
        assert_eq!(route.links, [3, 7]);
        assert_eq!(route.table, 51820);
        assert!(route.is_default());
    }

    #[test]
    fn only_an_uplink_with_neighbours_has_a_local_network() {
        const CARD: u32 = 2;
        const VPN: u32 = 3;
        const CONTAINERS: u32 = 4;
        let uplink = |link, family, has_neighbours| Uplink {
            link,
            family,
            has_neighbours,
        };
        // The VPN carries both families, and the containers have a router for IPv6.
        let uplinks = vec![
            uplink(CARD, INET, true),
            uplink(VPN, INET, false),
            uplink(VPN, INET6, false),
            uplink(CONTAINERS, INET6, true),
        ];
        let host = Host {
            uplinks,
            sites: Vec::new(),
        };
        for (family, prefix, links, public, private) in [
            (INET, 0, vec![CARD], Place::Internet, Place::Lan),
            (INET, 24, vec![CARD], Place::Lan, Place::Lan),
            (INET, 0, vec![VPN], Place::Internet, Place::Host),
            // One of the many routes of a VPN that leaves private networks alone.
            (INET, 11, vec![VPN], Place::Internet, Place::Host),
            (INET6, 0, vec![VPN], Place::Internet, Place::Host),
            (INET, 0, vec![CARD, VPN], Place::Internet, Place::Host),
            (INET, 16, vec![CONTAINERS], Place::Host, Place::Host),
            (INET6, 64, vec![CONTAINERS], Place::Lan, Place::Lan),
            (INET, 0, vec![CARD, CONTAINERS], Place::Host, Place::Host),
            (INET, 0, vec![], Place::Host, Place::Host),
        ] {
            let route = Route {
                family,
                prefix,
                table: MAIN_TABLE,
                kind: UNICAST,
                links,
            };
            assert_eq!(host.end_of(&route, false), public, "{route:?}");
            assert_eq!(host.end_of(&route, true), private, "{route:?}");
            let own = Route { kind: 2, ..route };
            assert_eq!(host.end_of(&own, true), Place::Host);
        }
    }

    /// Whatever the network of this machine is.
    #[test]
    fn the_kernel_answers() {
        let mut routes = Routes::new().unwrap();
        routes.refresh();
        for address in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let target = Target::ping(address.parse().unwrap());
            assert_eq!(routes.place(target), Place::Loopback);
        }
        routes.host().unwrap();
        for loopback in [[127, 0, 0, 1].into(), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
            for target in [
                Target::tcp(loopback, Some(443)),
                Target::udp(loopback, Some(53)),
                Target::ping(loopback),
            ] {
                let own = match routes.route(target) {
                    // There may be no IPv6 here.
                    Err(Errno::NETUNREACH) if loopback.is_ipv6() => continue,
                    own => own.unwrap(),
                };
                assert_eq!(own.kind, 2, "{target:?}");
                assert!(!routes.has_neighbours(own.links[0]).unwrap());
            }
        }
    }

    proptest! {
        #[test]
        fn no_message_makes_it_panic(bytes in vec(any::<u8>(), 0..200)) {
            for message in Message::all(&bytes) {
                let _ = Route::read(message.body);
                let _ = own_address(message.body);
                let _ = is_of_a_lan(message.body);
            }
            let _ = Route::read(&bytes);
            let _ = own_address(&bytes);
            let _ = is_of_a_lan(&bytes);
        }
    }
}
