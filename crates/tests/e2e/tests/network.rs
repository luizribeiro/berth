//! How far a real guest gets, on the host's own network. `roost-conformance` and the VM test `reach`
//! have more places, on networks of their own.
//! fixtures: debian-cloud-image
#![allow(clippy::unwrap_used)]

mod common;

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    thread,
    time::Duration,
};

use roost_api::Vm;
use roost_e2e::{Instance, Target, fixture};
use serde_json::json;

use common::{leaves_nothing, ok, read, spec_file, start};

/// The addresses of this machine that others know it by.
fn own_addresses() -> Vec<IpAddr> {
    // For documentation only. Nothing is sent there.
    let elsewhere: [(IpAddr, IpAddr); 2] = [
        (
            Ipv4Addr::UNSPECIFIED.into(),
            Ipv4Addr::new(192, 0, 2, 1).into(),
        ),
        (
            Ipv6Addr::UNSPECIFIED.into(),
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
        ),
    ];
    let own = |(from, to): (IpAddr, IpAddr)| {
        let socket = UdpSocket::bind((from, 0)).ok()?;
        socket.connect((to, 9)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    };
    elsewhere.into_iter().filter_map(own).collect()
}

/// Says a word to everybody who calls one of the addresses.
fn serve(addresses: &[IpAddr]) -> Vec<SocketAddr> {
    let listen = |address: &IpAddr| {
        let listener = TcpListener::bind((*address, 0)).unwrap();
        let service = listener.local_addr().unwrap();
        thread::spawn(move || {
            for mut caller in listener.incoming().flatten() {
                let _ = caller.write_all(b"roost");
            }
        });
        service
    };
    addresses.iter().map(listen).collect()
}

/// What `vm show` says about it.
async fn shown(node: &Instance) -> String {
    let text = ok(node, &["vm", "show", "web"]).await;
    let line = text.lines().find_map(|line| line.strip_prefix("reaches"));
    line.unwrap_or_else(|| panic!("{text}")).trim().to_owned()
}

#[tokio::test]
#[ignore = "e2e; shows net.reach-lan net.forward vm.set vm.show vm.restart on kvm-x86_64"]
async fn guest_reaches_its_host_only_if_somebody_said_so() {
    let own = own_addresses();
    assert!(!own.is_empty(), "this machine has no network");
    let services = serve(&own);
    let targets = services.iter();
    let targets = targets.map(|service| format!("(\"{}\", {})", service.ip(), service.port()));
    let targets = targets.collect::<Vec<_>>().join(", ");
    let script =
        include_str!("guest/network.py").replace("in SERVICES]", &format!("in [{targets}]]"));
    // It starts late in the boot, which goes on only when this command has ended.
    let run = ["systemd-run", "--no-block", "python3", "-c", &script];
    let user_data = json!({ "bootcmd": [run] });
    let saw = |reached: bool| {
        let reached = if reached { "True" } else { "False" };
        let reached = vec![reached; services.len()].join(", ");
        format!("roost-test: names=True services=[{reached}] quick=True.")
    };

    let node = start(Target::Qemu).await;
    let image = fixture("debian-cloud-image");
    let image = image.to_str().unwrap();
    let import = ["image", "import", "debian", image, "--format", "qcow2"];
    ok(&node, &import).await;
    let spec = json!({
        "protected": false,
        "nics": { "lan": { "forwards": { "web": { "guestPort": 80 } } } },
        "cloudInit": { "hostname": "web", "userData": format!("#cloud-config\n{user_data}") },
    });
    let file = spec_file(&node, "web", &spec);
    let create = [
        "vm", "create", "web", "--image", "debian", "--memory", "1G", "--file", &file,
    ];
    let web: Vm = read(&node, &create).await;
    let id = web.metadata.id.parse().unwrap();
    node.wait_console(&id, &saw(false)).await.unwrap();
    let lan = "the internet and the local network";
    assert_eq!(shown(&node).await, format!("{lan} (default of Roost)"));

    let mut caller = TcpStream::connect(web.status.forwards[0].host).unwrap();
    caller
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut heard = String::new();
    caller.read_to_string(&mut heard).unwrap();
    assert_eq!(heard, "guest");

    ok(&node, &["vm", "set", "web", "--reach", "all"]).await;
    let all = "everything that its host reaches, and the host itself";
    assert_eq!(shown(&node).await, format!("{all}, once it restarts"));
    ok(&node, &["vm", "restart", "web"]).await;
    node.wait_console(&id, &saw(true)).await.unwrap();
    assert_eq!(shown(&node).await, all);
    ok(&node, &["vm", "delete", "web", "--force"]).await;
    leaves_nothing(node).await;
}
