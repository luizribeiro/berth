//! Where an address is, as far as its number says.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use roost_types::Reach;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Internet,
    /// The networks at the interface through which the host reaches the internet, and private ones
    /// behind their router.
    Lan,
    /// The host itself, what only it reaches (containers, other VMs, whoever is behind a VPN, also one
    /// that carries everything), and addresses that mean
    /// something else to everybody who uses them.
    #[doc(alias = "net.reach-host")]
    Host,
    /// The host knows no way there now, and a connection goes on once it does.
    #[doc(alias = "net.reconnect")]
    Nowhere,
    /// Services of the host listen there that trust everybody on the machine.
    Loopback,
}

impl Place {
    pub fn is_within(self, reach: Reach) -> bool {
        match self {
            Self::Internet => true,
            Self::Lan => reach >= Reach::Lan,
            Self::Host | Self::Nowhere => reach >= Reach::All,
            Self::Loopback => false,
        }
    }
}

/// What a number says about an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Number {
    Public,
    /// Many networks use it, so the kernel has to say where it leads.
    Private,
    At(Place),
}

pub fn number(address: IpAddr) -> Number {
    match address {
        IpAddr::V4(address) => v4(address),
        IpAddr::V6(address) => v6(address),
    }
}

/// Many computers at once may answer, or nobody.
pub fn is_group(address: IpAddr) -> bool {
    address.is_multicast() || address == Ipv4Addr::BROADCAST
}

fn v4(address: Ipv4Addr) -> Number {
    // Services of clouds that trust whoever asks, at addresses that look public or like a LAN.
    const AZURE: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);
    const ALIBABA: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
    // Tailscale itself answers there, on the host.
    const TAILSCALE: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 100);
    match address.octets() {
        [0 | 127, ..] => Number::At(Place::Loopback),
        [169, 254, ..] | [192, 0, 0, _] | [224..=255, ..] => Number::At(Place::Host),
        _ if [AZURE, ALIBABA, TAILSCALE].contains(&address) => Number::At(Place::Host),
        [10, ..] | [192, 168, ..] | [172, 16..32, ..] | [100, 64..128, ..] | [198, 18 | 19, ..] => {
            Number::Private
        }
        _ => Number::Public,
    }
}

fn v6(address: Ipv6Addr) -> Number {
    match address.segments() {
        // Among them ::1 and IPv4 written as IPv6, which the kernel takes for IPv4.
        [0, 0, 0, 0, 0, 0 | 0xffff, ..] => Number::At(Place::Loopback),
        // Addresses that translators turn into IPv4.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => {
            let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
            match v4(Ipv4Addr::new(a, b, c, d)) {
                Number::Public => Number::Public,
                // Nobody can say in which network that is.
                Number::Private | Number::At(_) => Number::At(Place::Host),
            }
        }
        // The services of Amazon, Oracle, Alibaba, Google and Scaleway that trust whoever asks, and
        // of Tailscale.
        [0xfd00, 0xec2 | 0xc1, ..]
        | [0xfd00, 0x100, 0, 0, 0, 0, 0x100, 0x200]
        | [0xfd20, 0xce, 0, ..]
        | [0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42]
        | [0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x53] => Number::At(Place::Host),
        [0x64, 0xff9b, 1, ..] | [0xfc00..0xfe00 | 0xfec0..0xff00, ..] => Number::Private,
        [0x2000..0x4000, ..] => Number::Public,
        // Link-local, multicast, and what nobody has given out yet.
        _ => Number::At(Place::Host),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn addresses_with_a_meaning_are_known() {
        for (address, expected) in [
            ("0.0.0.0", Number::At(Place::Loopback)),
            ("127.0.0.53", Number::At(Place::Loopback)),
            ("::", Number::At(Place::Loopback)),
            ("::1", Number::At(Place::Loopback)),
            ("::127.0.0.1", Number::At(Place::Loopback)),
            ("::ffff:127.0.0.1", Number::At(Place::Loopback)),
            ("::ffff:198.51.100.1", Number::At(Place::Loopback)),
            ("169.254.169.254", Number::At(Place::Host)),
            ("168.63.129.16", Number::At(Place::Host)),
            ("100.100.100.200", Number::At(Place::Host)),
            ("fd00:ec2::254", Number::At(Place::Host)),
            ("fd00:c1::a9fe:a9fe", Number::At(Place::Host)),
            ("fd00:100::100:200", Number::At(Place::Host)),
            ("fd20:ce::254", Number::At(Place::Host)),
            ("fd00:42::42", Number::At(Place::Host)),
            ("fe80::1", Number::At(Place::Host)),
            ("ff02::fb", Number::At(Place::Host)),
            ("224.0.0.251", Number::At(Place::Host)),
            ("255.255.255.255", Number::At(Place::Host)),
            ("4000::1", Number::At(Place::Host)),
            ("64:ff9b::192.168.1.1", Number::At(Place::Host)),
            ("64:ff9b::127.0.0.1", Number::At(Place::Host)),
            ("2002:c0a8:101::1", Number::At(Place::Host)),
            ("64:ff9b::198.51.100.1", Number::Public),
            ("64:ff9b:1::1", Number::Private),
            ("172.15.0.1", Number::Public),
            ("172.16.0.1", Number::Private),
            ("172.31.255.255", Number::Private),
            ("172.32.0.1", Number::Public),
            ("100.64.0.1", Number::Private),
            ("fd12::1", Number::Private),
            ("198.51.100.1", Number::Public),
            ("2001:db8::1", Number::Public),
        ] {
            assert_eq!(number(address.parse().unwrap()), expected, "{address}");
        }
    }

    proptest! {
        /// The standard library has lists of its own.
        #[test]
        fn nothing_that_is_not_public_looks_public(v4: u32, v6: u128, close in 0u128..1 << 40) {
            let (v4, v6) = (Ipv4Addr::from(v4), Ipv6Addr::from(v6));
            for address in [v4.into(), v6.into(), Ipv6Addr::from(close).into()] {
                if number(address) == Number::Public {
                    prop_assert!(!address.is_loopback() && !address.is_unspecified());
                    prop_assert!(!is_group(address));
                }
            }
            if v4.is_private() || v4.is_link_local() {
                prop_assert_ne!(number(v4.into()), Number::Public);
            }
            if v6.is_unique_local() || v6.is_unicast_link_local() {
                prop_assert_ne!(number(v6.into()), Number::Public);
            }
            let mapped = v4.to_ipv6_mapped().into();
            prop_assert_eq!(number(mapped), Number::At(Place::Loopback));
        }

        #[test]
        fn who_reaches_more_reaches_the_rest(place in prop::sample::select(&PLACES[..])) {
            let open: Vec<_> = Reach::ALL.iter().map(|&reach| place.is_within(reach)).collect();
            prop_assert!(open.is_sorted());
            prop_assert_eq!(open[2], place != Place::Loopback);
        }
    }

    const PLACES: [Place; 5] = [
        Place::Internet,
        Place::Lan,
        Place::Host,
        Place::Nowhere,
        Place::Loopback,
    ];
}
