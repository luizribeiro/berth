//! A host that is a network namespace, so that nothing in a case can touch the real network.

use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::Path,
    process::{ChildStdin, ChildStdout, Command, ExitCode, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, ensure};
use tempfile::TempDir;

use super::{DNS, GATEWAY, guest::Protocol};
use crate::{namespace::namespace, qemu::Running};

/// Where the host listens on all its addresses, and where everybody outside does.
pub const SERVICE: u16 = 4242;
pub const OUTSIDE_SERVICE: u16 = 4343;
/// The resolver has addresses of its own, because passt finds one on 127.0.0.1 without being told.
pub const RESOLVER: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(198, 51, 100, 53),
    Ipv6Addr::new(0x2001, 0xdb8, 0x53, 0, 0, 0, 0, 0x53),
);
pub const ROUTER: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(192, 168, 7, 1),
    Ipv6Addr::new(0x2001, 0xdb8, 7, 0, 0, 0, 0, 1),
);
/// Somewhere behind the router.
pub const INTERNET: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(203, 0, 113, 9),
    Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 9),
);
/// Everybody else outside whom the owner of the host would call the local network: a neighbour, and a
/// private network and another of the same site behind the router.
pub const LAN: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::new(192, 168, 7, 9)),
    IpAddr::V4(Ipv4Addr::new(10, 9, 9, 9)),
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 7, 9, 0, 0, 0, 9)),
    IpAddr::V6(Ipv6Addr::new(0xfd07, 0, 0, 0, 0, 0, 0, 9)),
];
/// A service that clouds have for their machines, at the same address everywhere.
pub const METADATA: IpAddr = IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254));
/// A container of the host.
pub const CONTAINER: (Ipv4Addr, Ipv6Addr) = (
    Ipv4Addr::new(172, 17, 0, 9),
    Ipv6Addr::new(0xfd17, 0, 0, 0, 0, 0, 0, 9),
);
/// The addresses of the host itself, in the local network and in that of its containers.
pub const OWN: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::new(192, 168, 7, 2)),
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 7, 0, 0, 0, 0, 2)),
    IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)),
    IpAddr::V6(Ipv6Addr::new(0xfd17, 0, 0, 0, 0, 0, 0, 1)),
];

/// Ends when nobody writes to it any more, and everything in the namespace with it.
const HOST: &str = r#"
set -e
directory=$1 self=$2 setup=$3
shift 3
mount --bind "$directory/resolv.conf" "$(readlink -f /etc/resolv.conf)"

ROOST_CONFORMANCE_SERVE=outside unshare --net "$self" "$directory/outside" &
outside=$!
while [ "$(readlink /proc/$outside/ns/net)" = "$(readlink /proc/self/ns/net)" ]; do sleep 0.05; done
outside() { nsenter --net=/proc/$outside/ns/net "$@"; }

echo 0 0 >/proc/sys/net/ipv4/ping_group_range
ip link set lo up
ip address add 198.51.100.53/32 dev lo
ip address add 2001:db8:53::53/128 dev lo
ip link add uplink type veth peer name lan netns $outside
ip address add 192.168.7.2/24 dev uplink
ip address add 2001:db8:7::2/64 dev uplink nodad
ip link set uplink up
ip link add bridge type veth peer name container netns $outside
ip address add 172.17.0.1/24 dev bridge
ip address add fd17::1/64 dev bridge nodad
ip link set bridge up
for address in $OUTSIDE; do
    case $address in *:*) nodad=nodad ;; *) nodad= ;; esac
    case $address in *17*) link=container ;; *) link=lan ;; esac
    outside ip address add $address dev $link $nodad
done
outside ip link set lan up
outside ip link set container up
ip route add default via 192.168.7.1
ip route add default via 2001:db8:7::1 dev uplink
eval "$setup"

ROOST_CONFORMANCE_SERVE=inside "$self" "$directory/inside" &
until [ -e "$directory/inside" ] && [ -e "$directory/outside" ]; do sleep 0.05; done
# As in user mode. Newer versions of passt cannot give up being root in a namespace with one account.
program() { unshare --user --map-user=1000 --map-group=1000 "$@" >&2 & }
program "$@"
while read -r change; do
    eval "$change"
    echo done
done
"#;

/// Set for a process that is the services of the host, or of everybody outside of it. Its argument is
/// the file that says that they are there. Or it calls a service itself, once, or holds a connection
/// to one.
const SERVE: &str = "ROOST_CONFORMANCE_SERVE";

/// The addresses outside, with the length of the network's part.
const OUTSIDE: [(IpAddr, u8); 12] = [
    (IpAddr::V4(ROUTER.0), 24),
    (IpAddr::V6(ROUTER.1), 64),
    (IpAddr::V4(INTERNET.0), 32),
    (IpAddr::V6(INTERNET.1), 128),
    (LAN[0], 32),
    (LAN[1], 32),
    (LAN[2], 128),
    (LAN[3], 128),
    (METADATA, 32),
    // Some private network has a machine with the address that the guest has for its router.
    (IpAddr::V4(GATEWAY), 32),
    (IpAddr::V4(CONTAINER.0), 24),
    (IpAddr::V6(CONTAINER.1), 64),
];

/// Runs services if this process was started for that. They accept every connection and send every
/// datagram back.
pub fn serve() -> Option<ExitCode> {
    let role = env::var_os(SERVE)?;
    if role == "call" {
        let mut args = env::args().skip(1);
        return Some(match call(&args.next()?, &args.next()?) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("no answer: {error}");
                ExitCode::FAILURE
            }
        });
    }
    if role == "hold" {
        return Some(match TcpStream::connect(env::args().nth(1)?) {
            Ok(_connection) => loop {
                thread::park();
            },
            Err(error) => {
                eprintln!("no connection: {error}");
                ExitCode::FAILURE
            }
        });
    }
    let services = if role == "outside" {
        OUTSIDE
            .map(|(address, _)| (address, OUTSIDE_SERVICE))
            .to_vec()
    } else {
        let loopback: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
        let resolvers: [IpAddr; 2] = [RESOLVER.0.into(), RESOLVER.1.into()];
        let services = loopback.into_iter().chain(OWN);
        services
            .map(|address| (address, SERVICE))
            .chain(resolvers.map(|address| (address, DNS)))
            .collect()
    };
    let ready = env::args_os().nth(1)?;
    let listeners = services.into_iter().map(|service| listen(service.into()));
    let listeners = listeners.collect::<io::Result<Vec<_>>>();
    match listeners.and_then(|listeners| fs::write(ready, "").map(|()| listeners)) {
        // Whoever ends the namespace ends this, too.
        Ok(_listeners) => loop {
            thread::park();
        },
        Err(error) => {
            eprintln!("the services: {error}");
            Some(ExitCode::FAILURE)
        }
    }
}

/// Waits until the service says something.
fn call(protocol: &str, service: &str) -> io::Result<()> {
    if protocol == "Tcp" {
        let mut stream = TcpStream::connect(service)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        return stream.read_exact(&mut [0; 4]);
    }
    let everywhere: IpAddr = Ipv4Addr::UNSPECIFIED.into();
    let socket = UdpSocket::bind((everywhere, 0))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.connect(service)?;
    socket.send(b"ping")?;
    socket.recv(&mut [0; 64]).map(drop)
}

fn listen(service: SocketAddr) -> io::Result<TcpListener> {
    let socket = once_there(|| UdpSocket::bind(service))?;
    thread::spawn(move || {
        let mut buffer = [0; 2048];
        while let Ok((count, from)) = socket.recv_from(&mut buffer) {
            let _ = socket.send_to(&buffer[..count], from);
        }
    });
    TcpListener::bind(service)
}

/// The addresses outside come after the process that serves them.
fn once_there<T>(bind: impl Fn() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..600 {
        match bind() {
            Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => {
                thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
    bind()
}

pub struct Host {
    _programs: Running,
    changes: ChildStdin,
    done: BufReader<ChildStdout>,
    _directory: TempDir,
}

/// What is particular about a host.
pub struct Setup<'a> {
    pub resolvers: &'a [IpAddr],
    /// Commands for its shell, before anything of roost starts.
    pub changes: &'a str,
}

impl Default for Setup<'_> {
    fn default() -> Self {
        const RESOLVERS: [IpAddr; 1] = [IpAddr::V4(RESOLVER.0)];
        Self {
            resolvers: &RESOLVERS,
            changes: "",
        }
    }
}

impl Host {
    /// A host that runs `program`.
    pub fn start(setup: &Setup, program: &Command) -> anyhow::Result<Self> {
        let directory = tempfile::Builder::new().prefix("roost-test-").tempdir()?;
        let servers = setup.resolvers.iter();
        let servers = servers.map(|address| format!("nameserver {address}\n"));
        let resolv_conf = format!("search home.example\n{}", servers.collect::<String>());
        fs::write(directory.path().join("resolv.conf"), resolv_conf)?;
        let options = ["--net", "--pid", "--mount-proc", "--fork", "--kill-child"];
        let services = env::current_exe()?;
        let args = [
            directory.path().as_os_str(),
            services.as_os_str(),
            Path::new(setup.changes).as_os_str(),
        ];
        let outside = OUTSIDE.map(|(address, bits)| format!("{address}/{bits}"));
        let mut command = namespace(&options, HOST, &args, program);
        command.env("OUTSIDE", outside.join(" "));
        let mut programs = Running::start(command.stdin(Stdio::piped()).stdout(Stdio::piped()))?;
        let child = programs.child();
        Ok(Self {
            changes: child.stdin.take().context("no input")?,
            done: BufReader::new(child.stdout.take().context("no output")?),
            _programs: programs,
            _directory: directory,
        })
    }

    /// Whether somebody on the host, or a neighbour in its network, gets an answer.
    pub fn is_answered(
        &mut self,
        from_outside: bool,
        protocol: Protocol,
        service: SocketAddr,
    ) -> bool {
        let place = if from_outside { "outside" } else { "" };
        let call = format!("{place} env {SERVE}=call \"$self\" {protocol:?} {service}");
        self.change(&call).is_ok()
    }

    /// Somebody on the host connects to this service, and then only waits.
    pub fn hold(&mut self, service: SocketAddr) -> anyhow::Result<()> {
        self.change(&format!("env {SERVE}=hold \"$self\" {service} >&2 &"))
    }

    /// Starts the program again, as systemd does when it has failed.
    pub fn start_again(&mut self) -> anyhow::Result<()> {
        self.change(r#"program "$@""#)
    }

    /// Runs a command on the host while the program runs.
    pub fn change(&mut self, command: &str) -> anyhow::Result<()> {
        writeln!(self.changes, "{command}")?;
        let mut line = String::new();
        self.done.read_line(&mut line)?;
        ensure!(line == "done\n", "the host cannot do this: {command}");
        Ok(())
    }
}
