//! Decides about each frame of a guest. passt answers questions about the network itself, and makes
//! connections of the host out of what else it understands.

use std::{
    collections::HashMap,
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use roost_types::Reach;

use super::{
    RESOLVERS, ROUTERS,
    frames::{Content, Frame, Packet, Target},
    place::{Number, Place, is_group, number},
};

const DNS: u16 = 53;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// What nobody waits for.
    Drop,
    Refuse(Packet),
    /// Somebody asks whether the router is there.
    Pong(Packet),
    /// A question for a resolver of the host, where passt sends it.
    Resolve(Packet),
}

pub trait Places {
    /// Before a question whose answer has to be true now.
    fn refresh(&mut self);
    fn place(&mut self, target: Target) -> Place;
}

/// What is the same for a VM as long as it runs.
#[derive(Debug)]
pub struct Rules {
    pub reach: Reach,
    /// The ports of the guest that others may call.
    pub tcp: Vec<u16>,
    pub udp: Vec<u16>,
}

impl Rules {
    #[doc(alias = "net.isolation")]
    pub fn judge(
        &self,
        frame: &[u8],
        places: &mut impl Places,
        callers: &Callers,
        now: Instant,
    ) -> Verdict {
        let packet = match Frame::read(frame) {
            Some(Frame::Packet(packet)) => packet,
            Some(Frame::Arp) => return Verdict::Pass,
            None => return Verdict::Drop,
        };
        if is_configuration(&packet) {
            return Verdict::Pass;
        }
        let Packet { from, to, content } = packet;
        let loopback = Number::At(Place::Loopback);
        if number(from) == loopback || number(to) == loopback || is_group(from) {
            return Verdict::Drop;
        }
        if RESOLVERS.contains(&to) {
            return match content {
                Content::Connected { .. } => Verdict::Pass,
                Content::Connect { to: DNS, .. } | Content::Datagram { to: DNS, .. } => {
                    Verdict::Resolve(packet)
                }
                _ => Verdict::Refuse(packet),
            };
        }
        // Whoever calls a forwarded port on the host itself has this address for the guest. passt
        // would look for a call to it elsewhere.
        let is_router = ROUTERS.contains(&to);
        if is_router && content == Content::Ping {
            return Verdict::Pong(packet);
        }
        if !is_router {
            // passt makes a connection for the others.
            let is_new = !matches!(content, Content::Connected { .. });
            if self.is_open(packet.target(), places, is_new) {
                return Verdict::Pass;
            }
        }
        // Somebody who called a forwarded port gets an answer, wherever that is.
        let answers = match content {
            Content::Connected { from, .. } => self.tcp.contains(&from),
            Content::Datagram {
                from: port,
                to: callers_port,
            } => {
                let ends = Ends {
                    caller: SocketAddr::new(to, callers_port),
                    guest: SocketAddr::new(from, port),
                };
                callers.are_heard(ends, now)
            }
            _ => false,
        };
        match content {
            _ if answers => Verdict::Pass,
            // The way there may be back since the last connection began.
            Content::Connected { .. }
                if !is_router && self.is_open(packet.target(), places, true) =>
            {
                Verdict::Pass
            }
            Content::Connected { .. } => Verdict::Drop,
            _ if is_group(to) => Verdict::Drop,
            _ => Verdict::Refuse(packet),
        }
    }

    fn is_open(&self, to: Target, places: &mut impl Places, look_again: bool) -> bool {
        if self.reach == Reach::All {
            return true;
        }
        if look_again {
            places.refresh();
        }
        places.place(to).is_within(self.reach)
    }

    /// Sees every frame for the guest, which come from passt. Whether somebody uses a forwarded port
    /// with it.
    pub fn listen(&self, frame: &[u8], callers: &Callers, now: Instant) -> bool {
        if self.tcp.is_empty() && self.udp.is_empty() {
            return false;
        }
        let Some(Frame::Packet(packet)) = Frame::read(frame) else {
            return false;
        };
        match packet.content {
            // passt keeps asking an open connection in which nothing happens whether it is still there,
            // so this also is somebody who only waits. A mere call is not, for nobody may answer it.
            Content::Connected { to, .. } => self.tcp.contains(&to),
            Content::Datagram { from, to } if self.udp.contains(&to) => {
                let ends = Ends {
                    caller: SocketAddr::new(packet.from, from),
                    guest: SocketAddr::new(packet.to, to),
                };
                callers.call(ends, now);
                !is_group(packet.to)
            }
            _ => false,
        }
    }
}

/// Questions of the guest about its network, which passt answers and never passes on.
fn is_configuration(packet: &Packet) -> bool {
    const DHCPV6_SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);
    match packet.content {
        Content::Discovery => true,
        Content::Datagram { from: 68, to: 67 } => {
            packet.to == Ipv4Addr::BROADCAST || ROUTERS.contains(&packet.to)
        }
        Content::Datagram { from: 546, to: 547 } => packet.to == DHCPV6_SERVERS,
        _ => false,
    }
}

/// Who has sent something to a forwarded UDP port.
#[derive(Debug, Default)]
pub struct Callers {
    talks: Mutex<HashMap<Ends, Talk>>,
    limits: Limits,
}

/// For passt, a guest that answers from another address of its own calls somebody.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Ends {
    caller: SocketAddr,
    guest: SocketAddr,
}

/// How long passt keeps the port of a caller after the last datagram. Afterwards an answer would be a
/// call.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    one_answer: Duration,
    more: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            one_answer: Duration::from_secs(30),
            more: Duration::from_secs(120),
        }
    }
}

impl Limits {
    /// passt takes over what the host has set for its own firewall, in this directory. Nobody is told
    /// whether it could read that, so what is shorter counts.
    pub fn read(directory: &Path) -> Self {
        let read = |name: &str, usual: Duration| {
            let text = fs::read_to_string(directory.join(name)).unwrap_or_default();
            let set = text.trim().parse().map(Duration::from_secs);
            set.map_or(usual, |set| set.min(usual))
        };
        let usual = Self::default();
        Self {
            one_answer: read("nf_conntrack_udp_timeout", usual.one_answer),
            more: read("nf_conntrack_udp_timeout_stream", usual.more),
        }
    }
}

/// What two have sent each other.
#[derive(Debug)]
struct Talk {
    last: Instant,
    calls: u8,
    answers: u8,
}

impl Talk {
    fn is_over(&self, limits: Limits, now: Instant) -> bool {
        let goes_on = self.answers > 0 && (self.calls > 1 || self.answers > 1);
        let limit = if goes_on {
            limits.more
        } else {
            limits.one_answer
        };
        now.duration_since(self.last) >= limit
    }
}

impl Callers {
    /// Anybody can call from any number of ports.
    const MOST: usize = 4096;

    pub fn new(limits: Limits) -> Self {
        Self {
            talks: Mutex::default(),
            limits,
        }
    }

    fn call(&self, ends: Ends, now: Instant) {
        let mut talks = self.talks.lock().unwrap_or_else(PoisonError::into_inner);
        let talk = talks.get_mut(&ends);
        if let Some(talk) = talk.filter(|talk| !talk.is_over(self.limits, now)) {
            talk.last = now;
            talk.calls = talk.calls.saturating_add(1);
            return;
        }
        if talks.len() >= Self::MOST {
            let oldest = talks.iter().min_by_key(|(_, talk)| talk.last);
            if let Some(oldest) = oldest.map(|(ends, _)| *ends) {
                talks.remove(&oldest);
            }
        }
        let talk = Talk {
            last: now,
            calls: 1,
            answers: 0,
        };
        talks.insert(ends, talk);
    }

    /// Whether the guest may send this as an answer. Each time makes it longer.
    fn are_heard(&self, ends: Ends, now: Instant) -> bool {
        let mut talks = self.talks.lock().unwrap_or_else(PoisonError::into_inner);
        let talk = talks.get_mut(&ends);
        let Some(talk) = talk.filter(|talk| !talk.is_over(self.limits, now)) else {
            return false;
        };
        talk.last = now;
        talk.answers = talk.answers.saturating_add(1);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use proptest::{collection::vec, prelude::*, sample::select};

    use super::{super::frames::testing::*, *};

    const TCP: u8 = 6;
    const UDP: u8 = 17;

    /// A host whose LAN is 192.168.7.0/24 and 2001:db8:7::/48, and that is 203.0.113.1 itself.
    struct World {
        refreshed: usize,
        /// Until somebody looks again.
        lost: bool,
    }

    impl Places for World {
        fn refresh(&mut self) {
            self.refreshed += 1;
            self.lost = false;
        }

        fn place(&mut self, target: Target) -> Place {
            let address = target.address;
            if let Number::At(place) = number(address) {
                return place;
            }
            if self.lost {
                return Place::Host;
            }
            match address {
                IpAddr::V4(address) => match address.octets() {
                    [192, 168, 7, 2] | [203, 0, 113, 1] | [172, ..] => Place::Host,
                    [192, 168, ..] | [10, ..] => Place::Lan,
                    _ => Place::Internet,
                },
                IpAddr::V6(address) => match address.segments() {
                    [0x2001, 0xdb8, 7, 0, .., 2] => Place::Host,
                    [0x2001, 0xdb8, 7, ..] => Place::Lan,
                    _ => Place::Internet,
                },
            }
        }
    }

    fn address(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn rules(reach: Reach) -> Rules {
        Rules {
            reach,
            tcp: vec![22],
            udp: vec![5353],
        }
    }

    struct Bench {
        rules: Rules,
        world: World,
        callers: Callers,
        now: Instant,
    }

    impl Bench {
        fn new(reach: Reach) -> Self {
            Self {
                rules: rules(reach),
                world: World {
                    refreshed: 0,
                    lost: false,
                },
                callers: Callers::default(),
                now: Instant::now(),
            }
        }

        fn judge(&mut self, frame: &[u8]) -> Verdict {
            let Self {
                rules,
                world,
                callers,
                now,
            } = self;
            rules.judge(frame, world, callers, *now)
        }

        fn send(&mut self, to: &str, number: u8, body: &[u8]) -> &'static str {
            let to = address(to);
            let from = address(if to.is_ipv4() {
                "10.0.2.15"
            } else {
                "2001:db8:7::77"
            });
            match self.judge(&frame(from, to, number, body)) {
                Verdict::Pass => "pass",
                Verdict::Drop => "drop",
                Verdict::Refuse(_) => "refuse",
                Verdict::Pong(_) => "pong",
                Verdict::Resolve(_) => "resolve",
            }
        }
    }

    #[test]
    fn a_guest_reaches_what_its_vm_may() {
        let tries = [
            ("198.51.100.1", ["pass", "pass", "pass"]),
            ("2001:db8:ffff::1", ["pass", "pass", "pass"]),
            ("192.168.7.9", ["refuse", "pass", "pass"]),
            ("2001:db8:7:9::1", ["refuse", "pass", "pass"]),
            ("203.0.113.1", ["refuse", "refuse", "pass"]),
            ("192.168.7.2", ["refuse", "refuse", "pass"]),
            ("2001:db8:7::2", ["refuse", "refuse", "pass"]),
            ("169.254.169.254", ["refuse", "refuse", "pass"]),
            ("fe80::1", ["refuse", "refuse", "pass"]),
            ("224.0.0.251", ["drop", "drop", "pass"]),
            ("ff02::fb", ["drop", "drop", "pass"]),
            ("255.255.255.255", ["drop", "drop", "pass"]),
            ("127.0.0.1", ["drop", "drop", "drop"]),
            ("0.0.0.0", ["drop", "drop", "drop"]),
            ("::1", ["drop", "drop", "drop"]),
            ("::", ["drop", "drop", "drop"]),
            ("::ffff:127.0.0.1", ["drop", "drop", "drop"]),
        ];
        for (to, expected) in tries {
            for (&reach, expected) in Reach::ALL.iter().zip(expected) {
                let mut bench = Bench::new(reach);
                let (icmp, ping) = ping(address(to));
                for (number, body) in [
                    (TCP, segment(5000, 443, SYN_ONLY)),
                    // The port of a guest that others may call does not let it call them.
                    (TCP, segment(22, 443, SYN_ONLY)),
                    (UDP, datagram(5000, 443)),
                    (UDP, datagram(5353, 443)),
                    (icmp, ping),
                ] {
                    let found = bench.send(to, number, &body);
                    assert_eq!(found, expected, "{reach} to {to}: {number} {body:?}");
                }
            }
        }
    }

    #[test]
    fn the_resolver_answers_only_questions_about_names() {
        for (&reach, to) in Reach::ALL.iter().zip(RESOLVERS.into_iter().cycle()) {
            let mut bench = Bench::new(reach);
            let to = to.to_string();
            let connect = segment(5000, 53, SYN_ONLY);
            assert_eq!(bench.send(&to, TCP, &connect), "resolve");
            assert_eq!(bench.send(&to, TCP, &segment(5000, 53, ACK_ONLY)), "pass");
            assert_eq!(bench.send(&to, UDP, &datagram(5000, 53)), "resolve");
            // passt passes this one on as well, to a port that nobody asked for.
            assert_eq!(
                bench.send(&to, TCP, &segment(5000, 853, SYN_ONLY)),
                "refuse"
            );
            assert_eq!(bench.send(&to, UDP, &datagram(5000, 853)), "refuse");
            assert_eq!(bench.world.refreshed, 0);
        }
    }

    #[test]
    fn whoever_calls_a_forwarded_port_gets_an_answer() {
        let mut bench = Bench::new(Reach::Internet);
        // From a forwarded TCP port, and from no other.
        assert_eq!(
            bench.send("192.168.7.9", TCP, &segment(22, 5000, ACK_ONLY)),
            "pass"
        );
        assert_eq!(
            bench.send("192.168.7.9", TCP, &segment(23, 5000, ACK_ONLY)),
            "drop"
        );

        let answer = datagram(5353, 5000);
        assert_eq!(bench.send("192.168.7.9", UDP, &answer), "refuse");
        let call = |from: &str, to| {
            frame(
                address(from),
                address("10.0.2.15"),
                UDP,
                &datagram(5000, to),
            )
        };
        for call in [call("192.168.7.9", 5353), call("192.168.7.8", 5000)] {
            bench.rules.listen(&call, &bench.callers, bench.now);
        }
        assert_eq!(bench.send("192.168.7.9", UDP, &answer), "pass");
        // For passt that is a call from the host, to whoever has this address there.
        let elsewhere = frame(address("10.0.2.99"), address("192.168.7.9"), UDP, &answer);
        assert!(matches!(bench.judge(&elsewhere), Verdict::Refuse(_)));
        // Not to somebody else, to another port, or from another one.
        assert_eq!(bench.send("192.168.7.8", UDP, &answer), "refuse");
        assert_eq!(
            bench.send("192.168.7.9", UDP, &datagram(5353, 5001)),
            "refuse"
        );
        assert_eq!(
            bench.send("192.168.7.9", UDP, &datagram(5354, 5000)),
            "refuse"
        );
        // As long as passt takes it for the same talk, which is longer after a second answer.
        for (silence, expected) in [(29, "pass"), (119, "pass"), (119, "pass"), (120, "refuse")] {
            bench.now += Duration::from_secs(silence);
            let found = bench.send("192.168.7.9", UDP, &answer);
            assert_eq!(found, expected, "after {silence} s");
        }
        bench
            .rules
            .listen(&call("192.168.7.9", 5353), &bench.callers, bench.now);
        bench.now += Duration::from_secs(30);
        assert_eq!(bench.send("192.168.7.9", UDP, &answer), "refuse");
    }

    /// shows net.forward-use on any
    #[test]
    fn only_what_goes_to_a_forwarded_port_is_use_of_it() {
        const GUEST: &str = "10.0.2.15";
        const PSH: u8 = 0x08;
        const FIN: u8 = 0x01;
        let bench = Bench::new(Reach::Internet);
        let tcp = |from, to, flags| (TCP, segment(from, to, flags));
        let udp = |from, to| (UDP, datagram(from, to));
        for (to, (number, body), expected) in [
            // A request on the web or in a web socket, and what else belongs to a connection.
            (GUEST, tcp(5000, 22, ACK_ONLY), true),
            (GUEST, tcp(5000, 22, ACK_ONLY | PSH), true),
            (GUEST, tcp(5000, 22, ACK_ONLY | FIN), true),
            ("2001:db8:7::77", tcp(5000, 22, ACK_ONLY), true),
            (GUEST, udp(5000, 5353), true),
            (GUEST, tcp(5000, 22, SYN_ONLY), false),
            // What the guest gets where it has called itself.
            (GUEST, tcp(443, 40_000, ACK_ONLY), false),
            (GUEST, tcp(22, 40_000, ACK_ONLY), false),
            (GUEST, udp(53, 40_000), false),
            // The ports of one protocol are not those of the other.
            (GUEST, tcp(5000, 5353, ACK_ONLY), false),
            (GUEST, udp(5000, 22), false),
            ("255.255.255.255", udp(5000, 5353), false),
            ("224.0.0.251", udp(5353, 5353), false),
            ("ff02::fb", udp(5353, 5353), false),
            (GUEST, ping(address(GUEST)), false),
        ] {
            let to = address(to);
            let from = address(if to.is_ipv4() {
                "192.168.7.9"
            } else {
                "2001:db8:7::9"
            });
            let frame = frame(from, to, number, &body);
            let is_use = bench.rules.listen(&frame, &bench.callers, bench.now);
            assert_eq!(is_use, expected, "to {to}: {number} {body:?}");
        }
        let question = [&[0xff; 12][..], &[8, 6, 0, 1, 8, 0, 6, 4, 0, 1], &[7; 20]].concat();
        assert!(matches!(Frame::read(&question), Some(Frame::Arp)));
        assert!(!bench.rules.listen(&question, &bench.callers, bench.now));
    }

    /// Someone waits for a message in a web socket, and neither end has anything to say.
    #[test]
    fn a_connection_in_which_nothing_happens_is_in_use() {
        // As passt 2026_07_16 sends it once a minute, with an old number so that the guest answers.
        const STILL_THERE: [u8; 60] = [
            0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x9a, 0x55, 0x9a, 0x55, 0x9a, 0x55, 0x08, 0x00,
            0x45, 0x00, 0x00, 0x28, 0x00, 0x00, 0x40, 0x00, 0xff, 0x06, 0x63, 0xbf, 0x0a, 0x00,
            0x02, 0x02, 0x0a, 0x00, 0x02, 0x0f, 0xce, 0x8e, 0x00, 0x16, 0x2a, 0x1a, 0x1d, 0xf0,
            0x00, 0x00, 0x00, 0x01, 0x50, 0x10, 0x01, 0x00, 0x80, 0x14, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        let mut bench = Bench::new(Reach::Internet);
        let is_use = |bench: &Bench| bench.rules.listen(&STILL_THERE, &bench.callers, bench.now);
        assert!(is_use(&bench));
        // Most VMs forward no UDP port.
        bench.rules.udp.clear();
        assert!(is_use(&bench));
        bench.rules.tcp.clear();
        assert!(!is_use(&bench));
    }

    /// Some hosts forget sooner than others who has talked to whom.
    #[test]
    fn the_guest_does_not_answer_whom_passt_has_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let read = |one: &str, more: &str| {
            for (name, text) in [("", one), ("_stream", more)] {
                let name = format!("nf_conntrack_udp_timeout{name}");
                fs::write(directory.path().join(name), text).unwrap();
            }
            let limits = Limits::read(directory.path());
            [limits.one_answer, limits.more].map(|limit| limit.as_secs())
        };
        assert_eq!(read("10\n", "60\n"), [10, 60]);
        assert_eq!(read("300\n", "600\n"), [30, 120]);
        assert_eq!(read("", "never"), [30, 120]);
        read("10\n", "60\n");

        let callers = Callers::new(Limits::read(directory.path()));
        let ends = Ends {
            caller: "192.168.7.9:5000".parse().unwrap(),
            guest: "10.0.2.15:5353".parse().unwrap(),
        };
        let start = Instant::now();
        callers.call(ends, start);
        assert!(!callers.are_heard(ends, start + Duration::from_secs(10)));
        assert!(callers.are_heard(ends, start + Duration::from_secs(9)));
    }

    #[test]
    fn callers_do_not_fill_the_memory() {
        let callers = Callers::default();
        let start = Instant::now();
        let ends = |number: u32| Ends {
            caller: SocketAddr::new(Ipv4Addr::from(number).into(), 1),
            guest: "10.0.2.15:5353".parse().unwrap(),
        };
        let most = u32::try_from(Callers::MOST).unwrap();
        for number in 0..most + 100 {
            let now = start + Duration::from_millis(number.into());
            callers.call(ends(number), now);
            // Who comes late does not cost anybody else the answer who is not the oldest.
            for (number, expected) in [(number, true), (number.saturating_sub(most - 1), true)] {
                let talks = callers.talks.lock().unwrap();
                assert_eq!(talks.contains_key(&ends(number)), expected);
            }
        }
        assert_eq!(callers.talks.into_inner().unwrap().len(), Callers::MOST);
    }

    /// For passt it is only a name of its own, and a machine of the LAN may have the same.
    #[test]
    fn the_router_is_there_and_nothing_else() {
        for &reach in Reach::ALL {
            let mut bench = Bench::new(reach);
            for router in ROUTERS.map(|router| router.to_string()) {
                let (icmp, echo) = ping(address(&router));
                assert_eq!(bench.send(&router, icmp, &echo), "pong");
                let connect = segment(5000, 443, SYN_ONLY);
                assert_eq!(bench.send(&router, TCP, &connect), "refuse");
                let connected = segment(5000, 443, ACK_ONLY);
                assert_eq!(bench.send(&router, TCP, &connected), "drop");
                assert_eq!(bench.send(&router, UDP, &datagram(5000, 443)), "refuse");
                // Whoever calls a forwarded port on the host itself has this address.
                let answer = segment(22, 5000, ACK_ONLY);
                assert_eq!(bench.send(&router, TCP, &answer), "pass");
            }
        }
    }

    /// The host has no router for a moment, and the guest calls somebody else meanwhile.
    #[test]
    fn a_connection_goes_on_once_the_way_is_back() {
        let mut bench = Bench::new(Reach::Internet);
        let connected = segment(5000, 443, ACK_ONLY);
        bench.world.lost = true;
        assert_eq!(bench.send("198.51.100.1", TCP, &connected), "pass");
        assert_eq!(bench.world.refreshed, 1);
        // As long as it is there, nobody asks for each packet.
        assert_eq!(bench.send("198.51.100.1", TCP, &connected), "pass");
        assert_eq!(bench.world.refreshed, 1);
    }

    #[test]
    fn a_guest_can_ask_for_its_address() {
        let mut bench = Bench::new(Reach::Internet);
        let ask = |from: &str, to: &str, ports: (u16, u16)| {
            frame(address(from), address(to), UDP, &datagram(ports.0, ports.1))
        };
        let [router, link_local] = ROUTERS.map(|router| router.to_string());
        for (from, to, ports, verdict) in [
            ("0.0.0.0", "255.255.255.255", (68, 67), Verdict::Pass),
            ("10.0.2.15", &router, (68, 67), Verdict::Pass),
            ("169.254.2.1", &link_local, (68, 67), Verdict::Pass),
            ("fe80::1", "ff02::1:2", (546, 547), Verdict::Pass),
            ("0.0.0.0", "255.255.255.255", (68, 68), Verdict::Drop),
            ("0.0.0.0", "198.51.100.1", (5000, 53), Verdict::Drop),
        ] {
            assert_eq!(bench.judge(&ask(from, to, ports)), verdict, "{from} {to}");
        }
        // A server in the LAN would give the addresses of the LAN away.
        assert_eq!(bench.send("192.168.7.1", UDP, &datagram(68, 67)), "refuse");
    }

    /// Whom passt would call for this frame, read as passt reads it, which overlooks more than roost
    /// does: the address, the port, and the address and port of the guest.
    fn passt_calls(frame: &[u8]) -> Option<(IpAddr, u16, SocketAddr)> {
        let word = |bytes: &[u8], at: usize| {
            Some(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
        };
        let bytes = frame.get(14..)?;
        let (own, to, mut number, mut body): (IpAddr, IpAddr, _, _) = match word(frame, 12)? {
            0x0800 => {
                let header = usize::from(bytes.first()? & 15) * 4;
                let part = word(bytes, 6)? & !0x4000 != 0;
                if header < 20 || part {
                    return None;
                }
                let own = <[u8; 4]>::try_from(bytes.get(12..16)?).ok()?;
                let to = <[u8; 4]>::try_from(bytes.get(16..20)?).ok()?;
                let body = bytes.get(header..usize::from(word(bytes, 2)?))?;
                (own.into(), to.into(), *bytes.get(9)?, body)
            }
            0x86dd => {
                let own = <[u8; 16]>::try_from(bytes.get(8..24)?).ok()?;
                let to = <[u8; 16]>::try_from(bytes.get(24..40)?).ok()?;
                (own.into(), to.into(), *bytes.get(6)?, bytes.get(40..)?)
            }
            _ => return None,
        };
        while to.is_ipv6() && [0, 43, 60].contains(&number) {
            number = *body.first()?;
            body = body.get(8 * (1 + usize::from(*body.get(1)?))..)?;
        }
        match number {
            6 if body.len() >= 20 && body[13] & 0x12 == 2 => {}
            17 if body.len() >= 8 => {}
            1 if body.first() == Some(&8) => return Some((to, 0, (own, 0).into())),
            58 if body.first() == Some(&128) => return Some((to, 0, (own, 0).into())),
            _ => return None,
        }
        let (from, port) = (word(body, 0)?, word(body, 2)?);
        // It answers these itself.
        (number != 17 || (port != 67 && port != 547)).then_some((to, port, (own, from).into()))
    }

    fn some_address() -> impl Strategy<Value = IpAddr> {
        const KNOWN: [&str; 19] = [
            "10.0.2.15",
            "fd62:6572:7468::53",
            "10.0.2.2",
            "198.51.100.1",
            "192.168.7.9",
            "192.168.7.2",
            "203.0.113.1",
            "169.254.1.1",
            "169.254.169.254",
            "127.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "2001:db8:ffff::1",
            "2001:db8:7::9",
            "2001:db8:7::2",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:198.51.100.1",
            "fe80::1",
        ];
        prop_oneof![
            4 => select(&KNOWN[..]).prop_map(address),
            1 => any::<u32>().prop_map(|bits| Ipv4Addr::from(bits).into()),
            1 => any::<u128>().prop_map(|bits| Ipv6Addr::from(bits).into()),
        ]
    }

    /// Mostly right, so that a change of a few bytes comes near to what passes.
    fn some_frame() -> impl Strategy<Value = Vec<u8>> {
        let port = || {
            prop_oneof![
                select(vec![22u16, 53, 67, 68, 853, 5353, 5000]),
                any::<u16>()
            ]
        };
        let body = prop_oneof![
            (port(), port(), any::<u8>())
                .prop_map(|(from, to, flags)| (6, segment(from, to, flags))),
            (port(), port()).prop_map(|(from, to)| (6, segment(from, to, SYN_ONLY))),
            (port(), port()).prop_map(|(from, to)| (17, datagram(from, to))),
            (any::<u8>(), vec(any::<u8>(), 0..60)),
            select(vec!["1.1.1.1", "::1"]).prop_map(|to| ping(address(to))),
        ];
        let change = prop_oneof![
            (12usize..60, any::<u8>()),
            (
                12usize..60,
                select(vec![0u8, 1, 4, 6, 17, 58, 60, 0x45, 0x46, 0x60])
            ),
        ];
        let end = prop_oneof![3 => Just(usize::MAX), 1 => 0usize..120];
        // Another packet where the options of the header would be, for whoever overlooks them.
        let options = (prop_oneof![Just(0u8), 1u8..=5], port(), any::<u8>());
        let options = options.prop_map(|(words, from, flags)| (words, segment(from, 5000, flags)));
        (
            (some_address(), some_address(), options, body),
            (vec(change, 0..4), end, 0usize..8),
        )
            .prop_map(
                |((from, to, options, (number, body)), (changes, end, padding))| {
                    let from = match (from, to) {
                        (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_)) => from,
                        (_, IpAddr::V4(_)) => address("10.0.2.15"),
                        (_, IpAddr::V6(_)) => address("2001:db8:7::77"),
                    };
                    let (words, options) = options;
                    let body = [&options[..4 * usize::from(words)], &body].concat();
                    let mut frame = frame(from, to, number, &body);
                    if to.is_ipv4() {
                        frame[14] += words;
                    }
                    frame.extend(vec![0; padding]);
                    for (at, byte) in changes {
                        if let Some(old) = frame.get_mut(at) {
                            *old = byte;
                        }
                    }
                    frame.truncate(end);
                    frame
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        /// The promise. Whatever a guest sends, passt calls nobody for it whom the VM may not reach.
        #[test]
        fn no_frame_goes_further_than_the_vm_may(
            frame in prop_oneof![9 => some_frame(), 1 => vec(any::<u8>(), 0..200)],
            reach in select(Reach::ALL),
        ) {
            let mut bench = Bench::new(reach);
            let caller = "192.168.7.9:5000".parse().unwrap();
            let guest = "10.0.2.15:5353".parse().unwrap();
            bench.callers.call(Ends { caller, guest }, bench.now);
            let verdict = bench.judge(&frame);
            let called = passt_calls(&frame);
            if let (Verdict::Pass, Some((to, port, from))) = (verdict, called) {
                let place = bench.world.place(Target::ping(to));
                let allowed = place.is_within(reach)
                    || (SocketAddr::new(to, port) == caller && from == guest);
                prop_assert!(allowed, "{to} port {port} is {place:?}");
                prop_assert_ne!(place, Place::Loopback);
                prop_assert!(!ROUTERS.contains(&to) && !RESOLVERS.contains(&to));
                prop_assert!(reach == Reach::All || bench.world.refreshed == 1);
            }
            let mut out = Vec::new();
            match verdict {
                Verdict::Refuse(packet) => {
                    super::super::frames::refuse(&frame, &packet, &mut out);
                    prop_assert!(!out.is_empty() && out.len() < 300);
                }
                Verdict::Pong(packet) => {
                    super::super::frames::pong(&frame, &packet, &mut out);
                    prop_assert!(!out.is_empty() && out.len() <= frame.len() + 4);
                }
                Verdict::Resolve(packet) => {
                    prop_assert!(RESOLVERS.contains(&packet.to));
                    let called = called.map(|(to, port, _)| (to, port));
                    prop_assert_eq!(called, Some((packet.to, 53)));
                }
                Verdict::Pass | Verdict::Drop => {}
            }
        }
    }
}
