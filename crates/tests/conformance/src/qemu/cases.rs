//! Cases about files, processes and accounts that only this backend has.

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use roost_backend_qemu::parts;
use roost_caps::Cap;
use roost_hostfx::vm_uid;
use roost_lower::{Arg, SocketFile};
use roost_spec::CpuModel;
use roost_translate::EndpointIn;
use roost_types::{DeviceSlot, ImageFormat, Millis, Reach};
use roost_vmm_proto::{
    Ack, AgentEvent, Hint, PauseReason, RunClass, RunState, StopMode, VmmCommand, VmmEvent,
};
use serde_json::Value;

use super::{QemuBench, host::Host};
use crate::{
    bench::{Bench, Disk, Shape, Vm, World},
    cases::{ANSWER, Case, QUIET, boots_become, observed, quits, running},
    guest,
    namespace::namespace,
    net::{
        guest_answers_whoever_calls_it, guest_cannot_end_its_network,
        guest_cannot_reach_the_hosts_loopback,
        guest_does_not_reach_what_is_behind_a_vpn_of_its_host,
        guest_finds_names_once_its_host_does, guest_has_a_network_before_its_host,
        guest_has_the_same_address_without_a_network_of_its_host,
        guest_keeps_its_connections_when_the_way_is_back, guest_learns_nothing_about_its_host,
        guest_reaches_no_more_when_its_host_changes, guest_reaches_only_what_its_vm_may,
        guest_reaches_the_hosts_resolver, guest_reaches_the_internet_through_a_vpn_of_its_host,
        use_of_a_forwarded_port_is_noted,
    },
};

pub fn catalogue() -> Vec<Case> {
    let mut cases = vec![Case {
        shape: None,
        checks: &["isolation.account"],
        ..Case::new(
            "vmm_has_an_account_of_its_own",
            &[],
            vmm_has_an_account_of_its_own,
        )
    }];
    macro_rules! add {
        ($($case:ident [$($cap:ident),*] $(shows [$($shown:ident),+])?
           $(checks [$($check:literal),+])? $(refuses [$($refusal:literal),+])?
        ),+ $(,)?) => {
            cases.extend([$(
                Case::new(stringify!($case), &[$(Cap::$cap),*], $case)
                    $(.shows(&[$(Cap::$shown),+]))?
                    $(.checks(&[$($check),+]))?
                    $(.refuses(&[$($refusal),+]))?
            ),+]);
        };
    }
    add![
        vmm_has_every_part_that_roost_asks_for [SerialConsole] checks ["abi.devices"],
        launcher_refuses_a_crafted_overlay [] refuses ["disk.overlay"],
        vm_never_runs_with_less_than_its_launch_file_says [] refuses ["cpu.models"],
        nested_vm_never_runs_where_the_host_has_no_nesting [] refuses ["cpu.nested"],
        full_pool_pauses_the_guest [SerialConsole, Pause] checks ["lifecycle.pause"],
        vm_survives_its_vsock_sidecar [SerialConsole, Pause, VsockChannel]
            checks ["guest-channel.recovery"],
        statistics [] checks ["lifecycle.stats"],
        guest_cannot_reach_the_hosts_loopback [] checks ["net.isolation"],
        guest_reaches_the_hosts_resolver [] checks ["net.dns"],
        guest_learns_nothing_about_its_host [] checks ["net.isolation"],
        guest_has_a_network_before_its_host [] checks ["net.address"],
        guest_has_the_same_address_without_a_network_of_its_host [] checks ["net.address"],
        guest_finds_names_once_its_host_does [] checks ["net.dns"],
        guest_reaches_only_what_its_vm_may [] shows [ReachInternet, ReachLan, PortForward],
        guest_reaches_no_more_when_its_host_changes [] checks ["net.isolation"],
        guest_keeps_its_connections_when_the_way_is_back [] checks ["net.reconnect"],
        guest_reaches_the_internet_through_a_vpn_of_its_host [] checks ["net.reach-internet"],
        guest_does_not_reach_what_is_behind_a_vpn_of_its_host [] checks ["net.isolation"],
        guest_answers_whoever_calls_it [] checks ["net.forward"],
        use_of_a_forwarded_port_is_noted [] checks ["net.forward-use"],
        guest_cannot_end_its_network [] checks ["net.isolation"],
    ];
    cases
}

/// `EX_CONFIG`, with which the launcher says that starting again would not help.
const REFUSED: Option<i32> = Some(78);

/// QEMU is built with hardly anything else, so what it lacks shows only when a VM asks for it.
fn vmm_has_every_part_that_roost_asks_for() -> anyhow::Result<()> {
    let qcow2 = Disk::Guest(ImageFormat::Qcow2);
    let shape = Shape::new(&[qcow2, Disk::Blank, Disk::ReadOnly]).reaching(Reach::Internet);
    let mut bench = QemuBench::new(&shape)?;
    let args = &bench.plan.native.args;
    let asked = args.windows(2).filter_map(|pair| {
        let [Arg::Lit(flag), Arg::Lit(value)] = pair else {
            return None;
        };
        let kind = match &**flag {
            "-device" => "driver",
            "-object" => "qom-type",
            _ => return None,
        };
        let value: Value = serde_json::from_str(value).ok()?;
        Some(value[kind].as_str()?.to_owned())
    });
    let asked: BTreeSet<_> = asked.collect();
    let known: BTreeSet<_> = parts().map(str::to_owned).collect();
    ensure!(
        asked == known,
        "this case asks for {asked:?}, and roost can ask for {known:?}"
    );
    let mut vm = Vm::boot(&mut bench)?;
    vm.boots()?;
    // Without a file for a device, QEMU goes on without that device.
    let output = vm.campaign.vmm().output();
    ensure!(!output.contains("Failed to open"), "{output}");
    vm.finish()
}

/// A guest cannot write its overlay's header, but whoever can write the pool could name any file of
/// the host as the base.
fn launcher_refuses_a_crafted_overlay() -> anyhow::Result<()> {
    let bench = QemuBench::new(&Shape::small())?;
    let overlay = bench.overlay()?;
    let status = Command::new("qemu-img")
        .args(["rebase", "-u", "-F", "raw", "-b", "/etc/hostname"])
        .arg(&overlay)
        .status()?;
    ensure!(status.success(), "qemu-img failed");
    let (code, output) = bench.refused()?;
    ensure!(code == REFUSED, "exit code {code:?}: {output}");
    ensure!(output.contains("qcow2"), "it does not say why: {output}");
    Ok(())
}

/// When the host boots, systemd starts VMs from their last launch files. Nobody has asked whether the
/// host still has what they say.
fn vm_never_runs_with_less_than_its_launch_file_says() -> anyhow::Result<()> {
    // It has instructions that no other processor ever had.
    let cpu: CpuModel = "KnightsMill".parse()?;
    let host = Host::new()?;
    let mut facts = host.facts()?;
    let models = facts.native.cpu_models.get_or_insert_default();
    models.insert(cpu.to_string());
    let shape = Shape {
        cpu_model: cpu,
        ..Shape::small()
    };
    lacks_features(&QemuBench::made_for(host, &shape, facts)?)
}

/// A guest whose owner may run VMs in it would find out much later that it has lost that.
fn nested_vm_never_runs_where_the_host_has_no_nesting() -> anyhow::Result<()> {
    let host = Host::new()?;
    let mut facts = host.facts()?;
    facts.host.nesting = true;
    let vendor = &mut facts.host.cpu.vendor;
    let other = if vendor == "GenuineIntel" {
        "AuthenticAMD"
    } else {
        "GenuineIntel"
    };
    other.clone_into(vendor);
    let shape = Shape {
        nested: true,
        ..Shape::small()
    };
    lacks_features(&QemuBench::made_for(host, &shape, facts)?)
}

fn lacks_features(bench: &QemuBench) -> anyhow::Result<()> {
    let (code, output) = bench.refused()?;
    ensure!(code == Some(1), "exit code {code:?}: {output}");
    ensure!(
        output.contains("doesn't support requested features"),
        "it does not say why: {output}"
    );
    Ok(())
}

/// Runs this case again as root of a namespace that has the accounts of VMs, because the launcher
/// changes its account only in system mode.
fn vmm_has_an_account_of_its_own() -> anyhow::Result<()> {
    const INSIDE: &str = "ROOST_CONFORMANCE_INSIDE";
    const SCRIPT: &str = "mount -t tmpfs none /var/lib && mount -t tmpfs none /run && exec \"$@\"";
    if std::env::var_os(INSIDE).is_some() {
        return in_system_mode();
    }
    let mut itself = Command::new(std::env::current_exe()?);
    itself
        .arg(QemuBench::id())
        .arg("vmm_has_an_account_of_its_own")
        .env(INSIDE, "1");
    let (users, groups) = (accounts("/etc/subuid")?, accounts("/etc/subgid")?);
    let options = ["--mount", "--map-users", &users, "--map-groups", &groups];
    let output = namespace(&options, SCRIPT, &[], &itself).output()?;
    ensure!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Maps the first accounts of VMs to some that the user may give to a namespace.
fn accounts(file: &str) -> anyhow::Result<String> {
    const FIRST_UID: u32 = 900_000;
    let user = String::from_utf8(Command::new("id").arg("-un").output()?.stdout)?;
    let user = user.trim_end();
    let text = fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    let mut lines = text.lines().map(|line| line.split(':'));
    let first = lines.find_map(|mut line| (line.next() == Some(user)).then(|| line.next())?);
    let first = first.with_context(|| format!("{file} has no accounts for {user}"))?;
    Ok(format!("{FIRST_UID}:{first}:100"))
}

fn in_system_mode() -> anyhow::Result<()> {
    let mut bench = QemuBench::on(Host::in_system_mode()?, &Shape::small())?;
    let mut vm = Vm::boot(&mut bench)?;
    vm.boots()?;
    let account = vm_uid(bench.host.paths(), &bench.vm)?.context("the VM has no account")?;
    let statuses = vm.campaign.vmm().statuses()?;
    ensure!(statuses.len() == 2, "not the VMM and one sidecar");
    for status in statuses {
        let field = |name: &str| {
            let mut lines = status.lines().filter_map(|line| line.split_once(':'));
            let value = lines.find_map(|(field, value)| (field == name).then_some(value));
            value.map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        let everywhere = [&*account.to_string(); 4].join(" ");
        let none = "0".repeat(16);
        for (name, expected) in [
            ("Uid", &*everywhere),
            ("Gid", &everywhere),
            ("Groups", ""),
            ("NoNewPrivs", "1"),
            ("CapInh", &none),
            ("CapPrm", &none),
            ("CapEff", &none),
            ("CapBnd", &none),
            ("CapAmb", &none),
        ] {
            let actual = field(name);
            ensure!(
                actual.as_deref() == Some(expected),
                "{name} is {actual:?}, not {expected:?}:\n{status}"
            );
        }
    }
    let socket = fs::metadata(bench.socket(SocketFile::Qmp))?;
    let (owner, mode) = (socket.uid(), socket.mode() & 0o777);
    ensure!(
        (owner, mode) == (account, 0o600),
        "the socket belongs to {owner} with mode {mode:o}"
    );
    vm.expect(VmmCommand::Stop(StopMode::Quit), &Ack::Done)?;
    vm.exit()?;
    vm.finish()?;

    fs::write(bench.host.paths().uid_file(&bench.vm), "0\n")?;
    let (code, output) = bench.refused()?;
    ensure!(code == REFUSED, "exit code {code:?}: {output}");
    ensure!(
        output.contains("0 is not the account of a VM"),
        "it does not say why: {output}"
    );
    Ok(())
}

/// The guest must not see an error, because it would lose data.
fn full_pool_pauses_the_guest() -> anyhow::Result<()> {
    let mut bench = QemuBench::new(&Shape::small())?;
    bench.full = true;
    let mut vm = Vm::<QemuBench>::attach(bench.start()?.without_model())?;
    vm.expect(VmmCommand::Bringup, &Ack::BroughtUp)?;
    vm.boots()?;
    vm.write(&[guest::WRITE])?;
    let disk: DeviceSlot = "disk-d0".parse()?;
    let paused = VmmEvent::State(RunState::Paused {
        reason: PauseReason::IoError(disk.clone()),
    });
    vm.until("a pause for want of space", |events| {
        events.contains(&&paused)
    })?;
    let hint = VmmEvent::Hint(Hint::BlockIoError {
        slot: disk,
        no_space: true,
    });
    ensure!(
        vm.events().any(|event| *event == hint),
        "nobody said why: {}",
        vm.campaign.story()
    );

    let ballast = bench.full_pool().join("ballast");
    fs::remove_file(vm.campaign.vmm().inside(&ballast))?;
    vm.expect(VmmCommand::Resume, &Ack::Done)?;
    let written = char::from(guest::WRITE).to_string();
    vm.read_until(&written, Duration::from_secs(60))?;
    vm.expect(VmmCommand::Probe, &Ack::Done)?;
    vm.expect_state(RunClass::Running)?;
    vm.finish()
}

/// The proxy reaches the guest's agent through the sidecar, and finds out when nobody answers there.
fn vm_survives_its_vsock_sidecar() -> anyhow::Result<()> {
    let mut vm = running::<QemuBench>()?;
    vm.campaign.vmm().dial_vsock()?;
    vm.campaign.vmm().kill_vsock_sidecar()?;
    let start = Instant::now();
    while vm.campaign.vmm().dial_vsock().is_ok() {
        ensure!(start.elapsed() < ANSWER, "somebody still serves the ports");
        vm.wait(Millis(20))?;
    }
    vm.step(EndpointIn::Agent(AgentEvent::lost(
        "the vsock sidecar ended",
    )))?;
    vm.until("the loss of the channel", |events| {
        events
            .iter()
            .any(|event| matches!(event, VmmEvent::Agent(AgentEvent::Lost { .. })))
    })?;

    vm.wait(QUIET)?;
    observed(&mut vm)?;
    vm.expect_state(RunClass::Running)?;
    boots_become(&mut vm, 1)?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect(VmmCommand::Resume, &Ack::Done)?;
    quits(vm)
}

fn statistics() -> anyhow::Result<()> {
    let mut vm = running::<QemuBench>()?;
    match vm.request(VmmCommand::QueryStats)? {
        Ok(Ack::Stats(stats)) => ensure!(stats.block_read_bytes > 0, "nothing was read: {stats:?}"),
        other => bail!("{other:?}"),
    }
    vm.finish()
}
