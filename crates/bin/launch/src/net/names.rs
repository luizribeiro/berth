//! The resolvers of the host. passt learns of them once, when it starts, but a laptop has none until
//! it finds a network, and others in the next one.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::RESOLVERS;

/// Where the guest finds a resolver, and which one of the host that is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolver {
    pub guest: IpAddr,
    pub host: IpAddr,
}

#[doc(alias = "net.dns")]
pub struct Names {
    /// `resolv.conf` of the host.
    file: PathBuf,
    /// What passt was told, at most one of each address family.
    known: Vec<Resolver>,
    looked: Option<Instant>,
}

/// What becomes of a question for a resolver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Question {
    IsAnswered,
    IsLost,
    /// passt asks somebody whom the host would not ask any more, or does not know whom to ask.
    NeedsNewStart,
}

impl Names {
    /// A guest asks often, and hosts do not change that fast.
    const EVERY: Duration = Duration::from_secs(1);

    pub fn read(file: &Path) -> Self {
        Self {
            file: file.to_owned(),
            known: known(&servers(file)),
            looked: None,
        }
    }

    pub fn known(&self) -> &[Resolver] {
        &self.known
    }

    /// The guest asks for a name at one of `RESOLVERS`. Only then it matters what the host has by now.
    pub fn ask(&mut self, at: IpAddr, now: Instant) -> Question {
        let is_due = |looked| now.duration_since(looked) >= Self::EVERY;
        if self.looked.is_none_or(is_due) {
            self.looked = Some(now);
            if self.is_replaced() || self.is_outdated(at, &servers(&self.file)) {
                return Question::NeedsNewStart;
            }
        }
        match self.asks(at) {
            Some(_) => Question::IsAnswered,
            None => Question::IsLost,
        }
    }

    /// A system service has a mount of the file that was there when it started. That one never changes
    /// again once the host has another one in its place. Nobody can tell what is in that. The old
    /// resolver may even answer still, and know nothing of the VPN that the host has joined. But a host
    /// that asks itself, as with systemd-resolved, goes on doing so.
    fn is_replaced(&self) -> bool {
        (self.file.metadata()).is_ok_and(|metadata| metadata.nlink() == 0)
            && !self.known.iter().any(|known| known.host.is_loopback())
    }

    fn asks(&self, at: IpAddr) -> Option<IpAddr> {
        let mut known = self.known.iter();
        Some(known.find(|resolver| resolver.guest == at)?.host)
    }

    /// Whoever starts again cuts all connections of the guest, so one that the host has besides others
    /// is good enough. A host without any is between two networks.
    fn is_outdated(&self, at: IpAddr, now: &[IpAddr]) -> bool {
        match self.asks(at) {
            Some(host) => !now.is_empty() && !now.contains(&host),
            None => {
                let mut same = now.iter().filter(|host| host.is_ipv4() == at.is_ipv4());
                same.next().is_some() || (self.known.is_empty() && !now.is_empty())
            }
        }
    }
}

fn servers(file: &Path) -> Vec<IpAddr> {
    let server = |line: &str| {
        let mut words = line.split_whitespace();
        let address = (words.next()? == "nameserver").then(|| words.next())??;
        // passt itself finds the interface of a link-local address.
        match address.split('%').next()?.parse().ok()? {
            // The host asks itself there. passt ends when it is told one of these.
            IpAddr::V4(Ipv4Addr::UNSPECIFIED) => Some(Ipv4Addr::LOCALHOST.into()),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED) => Some(Ipv6Addr::LOCALHOST.into()),
            IpAddr::V4(Ipv4Addr::BROADCAST) => None,
            address => Some(address),
        }
    };
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().filter_map(server).collect()
}

/// The first resolver of each address family.
fn known(servers: &[IpAddr]) -> Vec<Resolver> {
    let first = |guest: IpAddr| {
        let mut servers = servers.iter();
        let host = servers.find(|host| host.is_ipv4() == guest.is_ipv4());
        host.map(|&host| Resolver { guest, host })
    };
    RESOLVERS.into_iter().filter_map(first).collect()
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;

    const LINES: &str =
        "search example.org\nnameserver\t192.0.2.1 # router\nnameserver fe80::1%eth0\n";

    struct Bench {
        _directory: tempfile::TempDir,
        names: Names,
        now: Instant,
    }

    impl Bench {
        fn new(text: &str) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("resolv.conf");
            std::fs::write(&file, text).unwrap();
            Self {
                names: Names::read(&file),
                now: Instant::now(),
                _directory: directory,
            }
        }

        /// What a guest hears at both addresses a while after the host has changed.
        fn after(&mut self, text: &str) -> [Question; 2] {
            std::fs::write(&self.names.file, text).unwrap();
            RESOLVERS.map(|at| {
                self.now += Names::EVERY;
                self.names.ask(at, self.now)
            })
        }
    }

    #[test]
    fn the_guest_never_hears_of_the_resolvers_of_the_host() {
        let [v4, v6] = RESOLVERS;
        let resolver = |guest, host: &str| Resolver {
            guest,
            host: host.parse().unwrap(),
        };
        for (text, expected) in [
            ("", vec![]),
            ("nameserver", vec![]),
            ("nameserver not an address\nnameservers 192.0.2.1", vec![]),
            (
                "nameserver 127.0.0.53\noptions edns0",
                vec![resolver(v4, "127.0.0.53")],
            ),
            (
                &format!("{LINES}nameserver 192.0.2.2"),
                vec![resolver(v4, "192.0.2.1"), resolver(v6, "fe80::1")],
            ),
            ("nameserver 2001:db8::1", vec![resolver(v6, "2001:db8::1")]),
            (
                "nameserver 255.255.255.255\nnameserver 0.0.0.0\nnameserver ::",
                vec![resolver(v4, "127.0.0.1"), resolver(v6, "::1")],
            ),
        ] {
            assert_eq!(Bench::new(text).names.known(), expected, "{text}");
        }
        let nowhere = Names::read(Path::new("/nonexistent/resolv.conf"));
        assert!(nowhere.known().is_empty());
    }

    #[test]
    fn passt_starts_again_only_if_that_changes_something() {
        use Question::{IsAnswered as Yes, IsLost as No, NeedsNewStart as New};
        for (before, after, expected) in [
            (LINES, LINES, [Yes, Yes]),
            (LINES, "", [Yes, Yes]),
            ("", "", [No, No]),
            // A VPN adds its own, and later that is gone.
            (
                "nameserver 192.0.2.1",
                "nameserver 10.8.0.1\nnameserver 192.0.2.1",
                [Yes, No],
            ),
            ("nameserver 192.0.2.1", "nameserver 10.8.0.1", [New, No]),
            // The host finds its first one.
            ("", "nameserver 192.0.2.1", [New, New]),
            ("", "nameserver 2001:db8::1", [New, New]),
            // One of the other family.
            ("nameserver 192.0.2.1", LINES, [Yes, New]),
            ("nameserver 192.0.2.1", "nameserver 2001:db8::1", [New, New]),
        ] {
            assert_eq!(
                Bench::new(before).after(after),
                expected,
                "{before:?} to {after:?}"
            );
            // Whoever starts again and again never gets to work.
            assert!(!Bench::new(after).after(after).contains(&New), "{after:?}");
        }
    }

    #[test]
    fn a_file_that_the_host_has_replaced_says_nothing_about_it() {
        let itself = "nameserver 127.0.0.53";
        for (text, expected) in [
            (LINES, Question::NeedsNewStart),
            // systemd-resolved writes a new file for every other change, too.
            (itself, Question::IsAnswered),
        ] {
            let mut bench = Bench::new(text);
            let mounted = std::fs::File::open(&bench.names.file).unwrap();
            let host = std::mem::replace(
                &mut bench.names.file,
                format!("/proc/self/fd/{}", mounted.as_raw_fd()).into(),
            );
            assert_eq!(bench.after(text)[0], Question::IsAnswered);
            std::fs::rename(&host, host.with_extension("old")).unwrap();
            assert_eq!(bench.after(text)[0], Question::IsAnswered);
            std::fs::remove_file(host.with_extension("old")).unwrap();
            let after = bench.names.ask(RESOLVERS[0], bench.now + Names::EVERY);
            assert_eq!(after, expected, "{text}");
        }
    }

    #[test]
    fn many_questions_read_the_file_once() {
        let mut bench = Bench::new("");
        let ask = |bench: &mut Bench| bench.names.ask(RESOLVERS[0], bench.now);
        assert_eq!(ask(&mut bench), Question::IsLost);
        std::fs::write(&bench.names.file, LINES).unwrap();
        bench.now += Duration::from_millis(999);
        assert_eq!(ask(&mut bench), Question::IsLost);
        bench.now += Duration::from_millis(1);
        assert_eq!(ask(&mut bench), Question::NeedsNewStart);
    }
}
