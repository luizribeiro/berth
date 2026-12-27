//! What roostd and roost-privd tell each other. A form that changes needs a new number, because
//! nothing else says that the two are of different versions. With a new number, another file is
//! compared here.
#![allow(clippy::unwrap_used)]

use std::{collections::BTreeSet, fmt::Debug, fmt::Write as _};

use roost_privd_proto::{
    ActiveState, AdmitImage, ArchiveJob, ArchiveKind, Arg, BundleProgram, ConsoleLog, CoreRequest,
    ExitRecord, HostFactsRaw, HostMode, HostRefusal, HostReply, HostRequest, HostResult,
    LAUNCH_VERSION, LaunchLimits, LaunchProcess, LaunchResource, LaunchResourceKind, LaunchStop,
    PROTO, PoolId, ProcessRole, RefusalKind, RenderedLaunch, SidecarRole, SocketFile, StopStep,
    StorageRequest, UnitState, UnitVerb, VolumeFormat, VolumeOp, VolumeReply, encode,
};
use roost_types::{
    Arch, Autostart, Blake3, Generation, GiB, ImageFormat, Incarnation, MiB, Millis, OperationId,
    Protocol, Reach, RuntimeId, Sha256, UnixMillis, VmId, VolumeId,
};
use serde::Serialize;

fn vm() -> VmId {
    VmId::new(UnixMillis(1), [1; 10])
}

fn volume(n: u8) -> VolumeId {
    VolumeId::new(UnixMillis(2), [n; 10])
}

fn run() -> Incarnation {
    Incarnation::new(UnixMillis(4), [4; 10])
}

fn write<T: Serialize + Debug>(out: &mut String, title: &str, message: &T) {
    let bytes = encode(message).unwrap();
    // Without the length in front, which is no part of the message.
    let hex: String = bytes[4..].iter().map(|b| format!("{b:02x}")).collect();
    writeln!(out, "{title}\n  {hex}").unwrap();
}

fn pool() -> PoolId {
    PoolId("default".parse().unwrap())
}

fn launch() -> RenderedLaunch {
    let resource = LaunchResource {
        slot: "kvm".parse().unwrap(),
        kind: LaunchResourceKind::Kvm,
    };
    RenderedLaunch {
        v: LAUNCH_VERSION,
        vm: vm(),
        generation: Generation(1),
        runtime: RuntimeId(Blake3::of(b"bundle")),
        vmm: LaunchProcess {
            role: ProcessRole::Vmm,
            program: BundleProgram::Qemu,
            argv: vec![Arg::Lit("-nodefaults".into())],
        },
        sidecars: Vec::new(),
        net: None,
        resources: vec![resource],
        limits: LaunchLimits {
            memory_max: MiB(256),
            tasks_max: 2,
            nofile: 3,
            cpu_weight: 4,
        },
        bringup_timeout: Millis(5),
        stop: LaunchStop {
            acpi: true,
            agent: false,
            graceful: Millis(6),
            quit_grace: Millis(7),
        },
        backend: "qemu".into(),
        native_digest: Blake3::of(b"argv"),
    }
}

/// Names every request, so that a new one cannot be forgotten below.
fn name(request: &HostRequest) -> &'static str {
    match request {
        HostRequest::Core(request) => match request {
            CoreRequest::Hello { .. } => "hello of the core",
            CoreRequest::Facts => "facts",
            CoreRequest::AllocateUid { .. } => "allocate uid",
            CoreRequest::Apply { .. } => "apply",
            CoreRequest::Unit { verb, .. } => match verb {
                UnitVerb::Start => "start",
                UnitVerb::Stop { .. } => "stop",
                UnitVerb::Kill => "kill",
                UnitVerb::ResetFailed => "reset failed",
            },
            CoreRequest::UnitStates => "unit states",
            CoreRequest::ExitRecord { .. } => "exit record",
            CoreRequest::Relay { .. } => "relay",
            CoreRequest::Forget { .. } => "forget",
            CoreRequest::SetAutostart { .. } => "set autostart",
            CoreRequest::Applied { .. } => "applied",
            CoreRequest::SetShutdownLimit { .. } => "set shutdown limit",
            CoreRequest::SetMemoryLimit { .. } => "set memory limit",
            CoreRequest::ConsoleLog { .. } => "console log",
            CoreRequest::Archive { .. } => "archive",
            CoreRequest::BlockMove { .. } => "block move",
            CoreRequest::RetireMove { .. } => "retire move",
            CoreRequest::ReleaseMove { .. } => "release move",
        },
        HostRequest::Storage(request) => match request {
            StorageRequest::Hello { .. } => "hello of the storage",
            StorageRequest::PutPool { .. } => "put pool",
            StorageRequest::CheckPool { .. } => "check pool",
            StorageRequest::DropPool { .. } => "drop pool",
            StorageRequest::AdmitImage(_) => "admit image",
            StorageRequest::RemoveImage { .. } => "remove image",
            StorageRequest::Volume(op) => match op {
                VolumeOp::CreateOverlay { .. } => "create overlay",
                VolumeOp::CreateBlank { .. } => "create blank",
                VolumeOp::CreateNvram { .. } => "create nvram",
                VolumeOp::CreateVzNvram { .. } => "create vz nvram",
                VolumeOp::Materialize { .. } => "materialize",
                VolumeOp::WriteSeed { .. } => "write seed",
                VolumeOp::Copy { .. } => "copy",
                VolumeOp::Attach { .. } => "attach",
                VolumeOp::Grow { .. } => "grow",
                VolumeOp::Detach { .. } => "detach",
                VolumeOp::Remove { .. } => "remove",
                VolumeOp::Usage { .. } => "usage",
            },
        },
    }
}

const REQUESTS: usize = 39;

fn requests() -> Vec<HostRequest> {
    let (vm, id, size) = (vm(), volume(2), GiB(9));
    let unit = |verb| CoreRequest::Unit { vm, verb };
    let digest = Sha256::of(b"image");
    let autostart = Some(Autostart { order: 1 });
    let operation = OperationId::new(UnixMillis(6), [6; 10]);
    let core = [
        CoreRequest::Hello { proto: PROTO },
        CoreRequest::Facts,
        CoreRequest::AllocateUid { vm },
        CoreRequest::Apply {
            launch: Box::new(launch()),
            autostart,
        },
        unit(UnitVerb::Start),
        unit(UnitVerb::Stop {
            graceful: Millis(8),
        }),
        unit(UnitVerb::Kill),
        unit(UnitVerb::ResetFailed),
        CoreRequest::UnitStates,
        CoreRequest::ExitRecord { vm },
        CoreRequest::Relay { run: true },
        CoreRequest::Forget { vm },
        CoreRequest::SetAutostart {
            vm,
            autostart: None,
        },
        CoreRequest::Applied { vm },
        CoreRequest::SetShutdownLimit { limit: Millis(8) },
        CoreRequest::SetMemoryLimit {
            limit: Some(MiB(4096)),
        },
        CoreRequest::ConsoleLog { vm, before: true },
        CoreRequest::Archive {
            vm,
            job: ArchiveJob {
                kind: ArchiveKind::Read,
                volumes: vec![volume(1)],
            },
        },
        CoreRequest::BlockMove { vm, operation },
        CoreRequest::RetireMove { vm, operation },
        CoreRequest::ReleaseMove { vm, operation },
    ];
    let storage = [
        StorageRequest::Hello { proto: PROTO },
        StorageRequest::PutPool {
            pool: pool(),
            path: Some("/srv/vms".into()),
        },
        StorageRequest::CheckPool {
            pool: pool(),
            path: Some("/srv/vms".into()),
        },
        StorageRequest::DropPool { pool: pool() },
        StorageRequest::AdmitImage(AdmitImage {
            pool: pool(),
            staged: "upload".parse().unwrap(),
            sha256: digest,
            format: ImageFormat::Raw,
            virtual_size: 1 << 30,
        }),
        StorageRequest::RemoveImage {
            pool: pool(),
            digest,
        },
    ];
    let volumes = [
        VolumeOp::CreateOverlay {
            id,
            vm,
            pool: pool(),
            base: digest,
            size,
        },
        VolumeOp::CreateBlank {
            id,
            vm: Some(vm),
            pool: pool(),
            size,
        },
        VolumeOp::CreateNvram {
            id,
            vm,
            pool: pool(),
        },
        VolumeOp::CreateVzNvram {
            id,
            vm,
            pool: pool(),
        },
        VolumeOp::Materialize {
            id,
            vm,
            pool: pool(),
            base: digest,
            size,
        },
        VolumeOp::WriteSeed {
            id,
            vm,
            pool: pool(),
            iso: vec![7; 3],
        },
        VolumeOp::Copy {
            from: volume(3),
            id,
            vm,
            pool: pool(),
        },
        VolumeOp::Attach { id, vm },
        VolumeOp::Grow { id, size },
        VolumeOp::Detach { id, vm },
        VolumeOp::Remove { id },
        VolumeOp::Usage { pool: pool() },
    ];
    let all = core.into_iter().map(Into::into);
    all.chain(storage.into_iter().map(Into::into))
        .chain(volumes.into_iter().map(Into::into))
        .collect()
}

fn exit(stop: Option<StopStep>) -> ExitRecord {
    ExitRecord {
        incarnation: run(),
        code: Some(1),
        signal: Some(9),
        oom: true,
        at: UnixMillis(5),
        stop,
    }
}

fn replies() -> Vec<(&'static str, HostReply)> {
    let facts = HostFactsRaw {
        arch: Arch::Aarch64,
        kernel: "7.0".into(),
        kvm: true,
        virtual_machine: Some(false),
        nesting: true,
        cpu_vendor: "vendor".into(),
        cpu_name: "processor".into(),
        cpu_features: ["aes".to_owned()].into(),
        cpu_threads: 8,
        memory: MiB(9),
        runtime: RuntimeId(Blake3::of(b"bundle")),
        programs: [(BundleProgram::Passt, "bin/passt".to_owned())].into(),
        guest_agent: Some("agent".into()),
        weighs_cpus: true,
    };
    let unit = UnitState {
        vm: vm(),
        vmm: ActiveState::Active,
        proxy: ActiveState::Failed,
        net: ActiveState::Inactive,
        generation: Generation(2),
        incarnation: Some(run()),
        damage: Some("why".into()),
    };
    // Named here for the same reason as the requests.
    let name = |reply: &HostReply| match reply {
        HostReply::Hello { .. } => "hello",
        HostReply::Facts(_) => "facts",
        HostReply::Volume(VolumeReply::Created { .. }) => "volume created",
        HostReply::Volume(VolumeReply::Usage { .. }) => "volume usage",
        HostReply::Volume(VolumeReply::Done) => "volume done",
        HostReply::Uid(_) => "uid",
        HostReply::Done => "done",
        HostReply::Units(_) => "units",
        HostReply::Exit(_) => "exit",
        HostReply::Applied(_) => "applied",
        HostReply::Console(_) => "console",
    };
    let replies = [
        HostReply::Hello {
            proto: PROTO,
            mode: HostMode::System,
            version: "0.1.0".into(),
        },
        HostReply::Facts(facts),
        HostReply::Volume(VolumeReply::Created { bytes: 1 }),
        HostReply::Volume(VolumeReply::Usage {
            total: 3,
            used: 2,
            free: 1,
        }),
        HostReply::Volume(VolumeReply::Done),
        HostReply::Uid(7),
        HostReply::Done,
        HostReply::Units(vec![unit]),
        HostReply::Exit(Some(exit(None))),
        HostReply::Applied(Some(Generation(3))),
        HostReply::Console(Some(ConsoleLog {
            incarnation: run(),
            output: vec![0, 255, 10],
        })),
    ];
    replies.map(|reply| (name(&reply), reply)).into()
}

/// The order of the variants is part of the form.
fn words(out: &mut String) {
    let base = Sha256::of(b"image");
    write(out, "modes", &[HostMode::User, HostMode::System]);
    let states = [
        ActiveState::Inactive,
        ActiveState::Activating,
        ActiveState::Active,
        ActiveState::Deactivating,
        ActiveState::Failed,
    ];
    write(out, "states", &states);
    let steps = [
        StopStep::Asked,
        StopStep::Quit,
        StopStep::GaveUp,
        StopStep::Kill,
    ];
    write(out, "steps of a stop", &steps);
    let refusals = [
        RefusalKind::Invalid,
        RefusalKind::NotOwned,
        RefusalKind::Exists,
        RefusalKind::Missing,
        RefusalKind::Busy,
        RefusalKind::NoSpace,
        RefusalKind::DigestMismatch,
        RefusalKind::Unsupported,
        RefusalKind::WrongInstance,
        RefusalKind::Io,
        RefusalKind::Internal,
    ];
    write(out, "refusals", &refusals);
    let programs = [
        BundleProgram::Qemu,
        BundleProgram::CloudHypervisor,
        BundleProgram::VhostDeviceVsock,
        BundleProgram::Passt,
        BundleProgram::VmmProxy,
    ];
    write(out, "programs", &programs);
    let roles = [ProcessRole::Vmm, ProcessRole::Sidecar(SidecarRole::Vsock)];
    write(out, "roles", &roles);
    let sockets = [
        SocketFile::Qmp,
        SocketFile::Events,
        SocketFile::Serial,
        SocketFile::Vhost,
        SocketFile::Net,
        SocketFile::VsockBase,
    ];
    write(out, "sockets", &sockets);
    let slot = || "root".parse().unwrap();
    let arguments = [
        Arg::Lit("a".into()),
        Arg::Fd(slot()),
        Arg::FdSet(slot()),
        Arg::RuntimePath(SocketFile::Net),
        Arg::Joined(vec![Arg::Lit("b".into())]),
    ];
    write(out, "arguments", &arguments);
    let resources = [
        LaunchResourceKind::Kvm,
        LaunchResourceKind::Volume {
            volume: volume(2),
            disk: "disk-root".parse().unwrap(),
            writable: true,
            format: VolumeFormat::Raw,
        },
        LaunchResourceKind::Volume {
            volume: volume(2),
            disk: "disk-root".parse().unwrap(),
            writable: false,
            format: VolumeFormat::Overlay { base, size: GiB(1) },
        },
        LaunchResourceKind::Image {
            digest: base,
            format: ImageFormat::Qcow2,
        },
        LaunchResourceKind::FirmwareCode,
        LaunchResourceKind::Nvram { volume: volume(2) },
        LaunchResourceKind::Seed { volume: volume(2) },
        LaunchResourceKind::Listener {
            socket: SocketFile::Qmp,
        },
    ];
    write(out, "resources", &resources);
    write(out, "architectures", &[Arch::X86_64, Arch::Aarch64]);
    write(out, "formats", &[ImageFormat::Qcow2, ImageFormat::Raw]);
    write(
        out,
        "archive actions",
        &[ArchiveKind::Read, ArchiveKind::Write],
    );
    write(out, "protocols", &[Protocol::Tcp, Protocol::Udp]);
    write(out, "reaches", &Reach::ALL);
}

#[test]
fn a_protocol_never_changes() {
    let mut out = String::new();
    let mut named = BTreeSet::new();
    for request in requests() {
        named.insert(name(&request));
        write(&mut out, name(&request), &request);
    }
    assert_eq!(named.len(), REQUESTS, "a request has no sample");
    out.push('\n');
    for (name, reply) in replies() {
        write::<HostResult>(&mut out, name, &Ok(reply));
    }
    let refusal = HostRefusal::new(RefusalKind::Unsupported, "why");
    write::<HostResult>(&mut out, "refusal", &Err(refusal));
    out.push('\n');
    words(&mut out);
    insta::assert_snapshot!(format!("protocol-{PROTO}"), out);
}

/// Whatever the protocol is, both sides can say which one they speak.
#[test]
fn a_hello_has_the_same_form_in_every_protocol() {
    let bytes = |message: &HostRequest| encode(message).unwrap();
    let core = CoreRequest::Hello { proto: 5 }.into();
    assert_eq!(bytes(&core), [0, 0, 0, 3, 0, 0, 5]);
    let storage = StorageRequest::Hello { proto: 5 }.into();
    assert_eq!(bytes(&storage), [0, 0, 0, 3, 1, 0, 5]);
    let answer: HostResult = Ok(HostReply::Hello {
        proto: 5,
        mode: HostMode::System,
        version: "2.0".into(),
    });
    let expected = b"\0\0\0\x08\0\0\x05\x01\x032.0";
    assert_eq!(encode(&answer).unwrap(), expected);
    let refusal: HostResult = Err(HostRefusal::new(RefusalKind::Unsupported, "no"));
    assert_eq!(encode(&refusal).unwrap(), b"\0\0\0\x05\x01\x07\x02no");
}
