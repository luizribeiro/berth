//! Which addresses anybody on the internet can reach, and which ones only because roostd runs where
//! it does.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

pub fn is_public(address: IpAddr) -> bool {
    match canonical(address) {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

/// An IPv4 address can also be written as an IPv6 address.
fn canonical(address: IpAddr) -> IpAddr {
    address.to_canonical()
}

/// The registry of special addresses of RFC 6890, and what came after it.
fn is_public_v4(address: Ipv4Addr) -> bool {
    let special = matches!(
        address.octets(),
        [0 | 10 | 127 | 240..=255, ..]
            | [100, 64..=127, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    );
    !special && !address.is_private() && !address.is_link_local() && !address.is_multicast()
}

/// Global unicast without the prefixes that have an IPv4 address inside or lead nowhere.
fn is_public_v6(address: Ipv6Addr) -> bool {
    match address.segments() {
        [0x2001, 0..=0x01ff, ..] | [0x2001, 0x0db8, ..] | [0x2002, ..] | [0x3fff, ..] => false,
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

/// A site often has several networks within one prefix of this length, and one firewall for all.
const SITE: u32 = 56;

/// The networks that this machine is part of. Their addresses may be public ones, and with IPv6
/// they usually are, but a firewall may keep the internet out of them.
#[derive(Debug, PartialEq, Eq)]
pub struct Nearby {
    v4: Vec<(Ipv4Addr, u32)>,
    v6: Vec<Ipv6Addr>,
}

impl Nearby {
    /// Read each time, because networks come and go.
    pub fn read() -> io::Result<Self> {
        let v4 = std::fs::read_to_string("/proc/net/fib_trie")?;
        let v6 = match std::fs::read_to_string("/proc/net/if_inet6") {
            // The kernel has no IPv6.
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            v6 => v6?,
        };
        Ok(Self {
            v4: networks_v4(&v4),
            v6: addresses_v6(&v6),
        })
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        match canonical(address) {
            IpAddr::V4(address) => self.v4.iter().any(|(network, length)| {
                let differs = network.to_bits() ^ address.to_bits();
                differs.leading_zeros() >= *length
            }),
            IpAddr::V6(address) => self.v6.iter().any(|own| {
                let differs = own.to_bits() ^ address.to_bits();
                differs.leading_zeros() >= SITE
            }),
        }
    }
}

/// Each address in the kernel's routing table is followed by lines like `/24 link UNICAST`. Routes
/// with the scope `universe` lead to a gateway.
fn networks_v4(table: &str) -> Vec<(Ipv4Addr, u32)> {
    let mut networks = Vec::new();
    let mut network = None;
    for line in table.lines().map(str::trim) {
        if let Some(address) = line.strip_prefix("|-- ") {
            network = address.parse().ok();
        }
        let mut words = line.split_whitespace();
        let length = words.next().and_then(|length| length.strip_prefix('/'));
        if let (Some(network), Some(length), Some("link" | "host")) = (
            network,
            length.and_then(|length| length.parse().ok()),
            words.next(),
        ) {
            networks.push((network, length));
        }
    }
    networks
}

/// Each line starts with an address of this machine, as 32 hexadecimal digits.
fn addresses_v6(table: &str) -> Vec<Ipv6Addr> {
    let addresses = table.lines().filter_map(|line| line.get(..32));
    let addresses = addresses.filter_map(|address| u128::from_str_radix(address, 16).ok());
    addresses.map(Ipv6Addr::from_bits).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_the_internet_are_public() {
        for public in [
            "1.1.1.1",
            "151.101.2.132",
            "2a04:4e42::644",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        for private in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.53",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.192",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "2002:7f00:1::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
    }

    const ROUTES: &str = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 198.51.100.0/24 2 0 2
        |-- 198.51.100.0
           /24 link UNICAST
     |-- 203.0.113.0
        /24 universe UNICAST
Local:
     |-- 192.0.2.7
        /32 host LOCAL
";
    const ADDRESSES: &str = "\
00000000000000000000000000000001 01 80 10 80       lo
20010db8000101000000000000000007 02 40 00 80     eth0
";

    #[test]
    fn the_networks_of_this_machine_are_nearby() {
        let nearby = Nearby {
            v4: networks_v4(ROUTES),
            v6: addresses_v6(ADDRESSES),
        };
        for (address, expected) in [
            ("198.51.100.200", true),
            ("::ffff:198.51.100.200", true),
            ("198.51.101.1", false),
            // Reached through a gateway.
            ("203.0.113.1", false),
            ("192.0.2.7", true),
            ("192.0.2.8", false),
            ("2001:db8:1:100::1", true),
            // Another network of the same site.
            ("2001:db8:1:1ff::1", true),
            ("2001:db8:1:200::1", false),
        ] {
            assert_eq!(
                nearby.contains(address.parse().unwrap()),
                expected,
                "{address}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_lists_networks_as_expected() {
        let nearby = Nearby::read().unwrap();
        assert!(nearby.contains("127.0.0.1".parse().unwrap()), "{nearby:?}");
    }
}
