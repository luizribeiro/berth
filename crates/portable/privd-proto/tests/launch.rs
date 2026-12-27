#![allow(clippy::unwrap_used)]

use berth_privd_proto::{
    Arg, BundleProgram, CoreRequest, FrameBuffer, HostForward, HostRequest, LAUNCH_VERSION,
    LaunchError, LaunchLimits, LaunchProcess, LaunchResource, LaunchResourceKind, LaunchStop,
    NetProcess, ProcessRole, RenderedLaunch, SidecarRole, SlotName, SocketFile, VolumeFormat,
    encode,
};
use berth_types::{
    Blake3, Generation, GiB, ImageFormat, Mac, MiB, Millis, Protocol, Reach, RuntimeId, Sha256,
    UnixMillis, VmId, VolumeId,
};
use proptest::prelude::*;

fn slot(name: &str) -> SlotName {
    name.parse().unwrap()
}

fn lit(text: &str) -> Arg {
    Arg::Lit(text.into())
}

fn volume(n: u8) -> VolumeId {
    VolumeId::new(UnixMillis(1), [n; 10])
}

fn launch() -> RenderedLaunch {
    let base = Sha256::of(b"image");
    let resource = |name: &str, kind| LaunchResource {
        slot: slot(name),
        kind,
    };
    RenderedLaunch {
        v: LAUNCH_VERSION,
        vm: VmId::new(UnixMillis(1), [0; 10]),
        generation: Generation(1),
        runtime: RuntimeId(Blake3::of(b"bundle")),
        vmm: LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: vec![
                lit("-add-fd"),
                Arg::Joined(vec![
                    lit("fd="),
                    Arg::Fd(slot("root")),
                    lit(",set="),
                    Arg::FdSet(slot("root")),
                ]),
                Arg::Joined(vec![
                    lit("file,filename=/dev/fdset/"),
                    Arg::FdSet(slot("root")),
                ]),
                Arg::RuntimePath(SocketFile::Vhost),
            ],
        },
        sidecars: vec![LaunchProcess {
            role: ProcessRole::Sidecar(SidecarRole::Vsock),
            program: BundleProgram::VhostDeviceVsock,
            argv: vec![Arg::RuntimePath(SocketFile::Vhost)],
        }],
        net: Some(NetProcess {
            mac: Mac::local_from([2, 0, 0, 0, 0, 1]),
            reach: Reach::Lan,
            forwards: vec![HostForward {
                protocol: Protocol::Tcp,
                host: "127.0.0.1:2222".parse().unwrap(),
                guest_port: 22,
            }],
        }),
        resources: vec![
            resource("kvm", LaunchResourceKind::Kvm),
            resource(
                "root",
                LaunchResourceKind::Volume {
                    volume: volume(1),
                    disk: "disk-root".parse().unwrap(),
                    writable: true,
                    format: VolumeFormat::Overlay {
                        base,
                        size: GiB(10),
                    },
                },
            ),
            resource(
                "root-base",
                LaunchResourceKind::Image {
                    digest: base,
                    format: ImageFormat::Qcow2,
                },
            ),
            resource("nvram", LaunchResourceKind::Nvram { volume: volume(2) }),
            resource(
                "qmp",
                LaunchResourceKind::Listener {
                    socket: SocketFile::Qmp,
                },
            ),
        ],
        limits: LaunchLimits {
            memory_max: MiB(2560),
            tasks_max: 256,
            nofile: 1024,
            cpu_weight: 100,
        },
        bringup_timeout: Millis(30_000),
        stop: LaunchStop {
            acpi: true,
            agent: true,
            graceful: Millis(90_000),
            quit_grace: Millis(5_000),
        },
        backend: "qemu".into(),
        native_digest: Blake3::of(b"argv"),
    }
}

fn refusal(change: impl FnOnce(&mut RenderedLaunch)) -> String {
    let mut launch = launch();
    change(&mut launch);
    launch.to_bytes().unwrap_err().to_string()
}

#[test]
fn a_launch_file_reads_back_unchanged() {
    let launch = launch();
    let bytes = launch.to_bytes().unwrap();
    assert_eq!(RenderedLaunch::from_bytes(&bytes).unwrap(), launch);

    let mut longer = bytes.clone();
    longer.push(0);
    for damaged in [&longer[..], &bytes[..bytes.len() - 1], &[]] {
        assert_eq!(
            RenderedLaunch::from_bytes(damaged),
            Err(LaunchError::Malformed)
        );
    }
}

/// VMs start from files that an earlier berthd wrote. A new shape needs a new version, and from the
/// first release on the reader for the one before has to stay.
#[test]
fn version_3_stays_readable() {
    let bytes = include_bytes!("launch-v3.bin");
    assert_eq!(RenderedLaunch::from_bytes(bytes).unwrap(), launch());
    assert_eq!(launch().to_bytes().unwrap(), bytes);
}

#[test]
fn a_launch_file_of_another_version_is_named_as_such() {
    let mut bytes = launch().to_bytes().unwrap();
    bytes[0] = 9;
    assert_eq!(
        RenderedLaunch::from_bytes(&bytes),
        Err(LaunchError::Version(9))
    );
}

#[test]
fn arguments_name_descriptors_by_their_place_in_the_list() {
    let launch = launch();
    assert_eq!(launch.fd(&slot("kvm")), Some(3));
    assert_eq!(launch.fd(&slot("root")), Some(4));
    assert_eq!(launch.fd(&slot("absent")), None);
    let argv = launch
        .argv(&launch.vmm, &|socket| format!("/rt/{}", socket.file_name()))
        .unwrap();
    assert_eq!(
        argv,
        [
            "-add-fd",
            "fd=4,set=4",
            "file,filename=/dev/fdset/4",
            "/rt/vhost.sock"
        ]
    );
}

#[test]
fn a_literal_can_only_name_descriptors() {
    for bad in [
        "/etc/shadow",
        "file=/dev/kvm",
        "../x",
        "/dev/fdset/../kvm",
        "/dev/fdset/3/x",
        "/dev/fdset",
        "a\nb",
        "a\0b",
    ] {
        let message = refusal(|launch| launch.vmm.argv.push(lit(bad)));
        assert!(message.contains("argument has a"), "{bad:?}: {message}");
        let message = refusal(|launch| launch.vmm.argv.push(Arg::Joined(vec![lit(bad)])));
        assert!(message.contains("argument has a"), "{bad:?}: {message}");
    }
    let mut launch = launch();
    launch.vmm.argv.push(lit("a=/dev/fdset/3,b=/dev/fd/12"));
    launch.validate().unwrap();
}

#[test]
fn every_rule_refuses_its_violation() {
    let kvm_again = |launch: &mut RenderedLaunch| {
        let mut kvm = launch.resources[0].clone();
        kvm.slot = slot("kvm2");
        launch.resources.push(kvm);
    };
    for (expected, message) in [
        ("generations", refusal(|l| l.generation = Generation(0))),
        ("version", refusal(|l| l.v = 1)),
        ("backend", refusal(|l| l.backend = "../x".into())),
        ("day", refusal(|l| l.bringup_timeout = Millis(u64::MAX))),
        ("hour", refusal(|l| l.stop.graceful = Millis(3_600_001))),
        ("minute", refusal(|l| l.stop.quit_grace = Millis(60_001))),
        ("memory", refusal(|l| l.limits.memory_max = MiB(u64::MAX))),
        ("task", refusal(|l| l.limits.tasks_max = 0)),
        ("descriptor limit", refusal(|l| l.limits.nofile = 3)),
        ("weight", refusal(|l| l.limits.cpu_weight = 0)),
        (
            "not a VMM",
            refusal(|l| l.vmm.program = BundleProgram::Passt),
        ),
        (
            "role does not allow",
            refusal(|l| l.sidecars[0].program = BundleProgram::Qemu),
        ),
        (
            "one role",
            refusal(|l| l.sidecars.push(l.sidecars[0].clone())),
        ),
        (
            "does not get",
            refusal(|l| l.sidecars[0].argv.push(Arg::Fd(slot("root")))),
        ),
        (
            "does not get",
            refusal(|l| l.vmm.argv.push(Arg::FdSet(slot("other")))),
        ),
        (
            "inside another",
            refusal(|l| l.vmm.argv.push(Arg::Joined(vec![Arg::Joined(vec![])]))),
        ),
        (
            "two resources",
            refusal(|l| l.resources.push(l.resources[0].clone())),
        ),
        ("repeats", refusal(kvm_again)),
        (
            "base image",
            refusal(|l| l.resources.retain(|r| r.slot != slot("root-base"))),
        ),
        (
            "another process",
            refusal(|l| {
                l.resources[4].kind = LaunchResourceKind::Listener {
                    socket: SocketFile::Vhost,
                };
            }),
        ),
        (
            "unicast",
            refusal(|l| l.net.as_mut().unwrap().mac = Mac::new([0xff; 6])),
        ),
        (
            "port is zero",
            refusal(|l| l.net.as_mut().unwrap().forwards[0].guest_port = 0),
        ),
        (
            "share a host port",
            refusal(|l| {
                let net = l.net.as_mut().unwrap();
                net.forwards.push(net.forwards[0]);
            }),
        ),
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
}

/// A short frame that describes a million nested arguments must be refused, not overflow the stack.
#[test]
fn deeply_nested_arguments_are_refused() {
    let request = HostRequest::Core(CoreRequest::Apply {
        launch: Box::new(RenderedLaunch {
            vmm: LaunchProcess {
                argv: vec![lit("nest-here")],
                ..launch().vmm
            },
            ..launch()
        }),
        autostart: None,
    });
    let frame = encode(&request).unwrap();
    let at = frame
        .windows(9)
        .position(|window| window == b"nest-here")
        .unwrap();
    let nested = [4, 1].repeat(1 << 19);
    let body: Vec<u8> = [&frame[4..at - 2], &nested, &frame[at - 2..]].concat();
    let mut buffer = FrameBuffer::default();
    buffer.push(&u32::try_from(body.len()).unwrap().to_be_bytes());
    buffer.push(&body);
    buffer.take::<HostRequest>().unwrap_err();
}

proptest! {
    #[test]
    fn damaged_launch_files_never_panic(at in 0usize..400, byte: u8, cut in 0usize..400) {
        let mut bytes = launch().to_bytes().unwrap();
        if let Some(target) = bytes.get_mut(at) {
            *target = byte;
        }
        bytes.truncate(bytes.len().saturating_sub(cut % 8));
        if let Ok(read) = RenderedLaunch::from_bytes(&bytes) {
            prop_assert_eq!(read.validate(), Ok(()));
        }
    }

    #[test]
    fn literals_never_smuggle_a_path(text in "[a-z=,./0-9]{0,24}") {
        let mut launch = launch();
        launch.vmm.argv = vec![lit(&text)];
        if launch.validate().is_ok() {
            let rest = text.replace("/dev/fdset/", "").replace("/dev/fd/", "");
            prop_assert!(!rest.contains('/'), "{text}");
        }
    }
}

#[test]
fn vz_is_an_additional_vmm_only() {
    let mut vz = launch();
    vz.backend = "vz".to_owned();
    vz.vmm.program = BundleProgram::Vz;
    vz.vmm.argv = vec![lit("{}")];
    vz.resources.clear();
    vz.net = None;
    vz.sidecars.clear();
    assert_eq!(
        RenderedLaunch::from_bytes(&vz.to_bytes().unwrap()).unwrap(),
        vz
    );
    assert_eq!(postcard::to_stdvec(&BundleProgram::Vz).unwrap(), [5]);
    assert!(refusal(|launch| launch.sidecars[0].program = BundleProgram::Vz).contains("sidecar"));
}
