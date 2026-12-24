//! Cases about files, processes and accounts that only this backend has.

use std::{fs, os::unix::fs::MetadataExt, process::Command, time::Duration};

use anyhow::{Context, bail, ensure};
use berth_hostfx::vm_uid;
use berth_lower::SocketFile;
use berth_types::DeviceSlot;
use berth_vmm_proto::{Ack, Hint, PauseReason, RunClass, RunState, StopMode, VmmCommand, VmmEvent};

use super::{QemuBench, host::Host};
use crate::{
    bench::{Bench, Shape, Vm},
    cases::{Case, running},
    guest,
    namespace::namespace,
    net::{guest_cannot_reach_the_hosts_loopback, guest_reaches_the_hosts_resolver},
};

macro_rules! catalogue {
    ($($case:ident),+ $(,)?) => {
        pub fn catalogue() -> Vec<(&'static str, Case)> {
            vec![$((stringify!($case), $case as Case)),+]
        }
    };
}

catalogue![
    launcher_refuses_a_crafted_overlay,
    vmm_has_an_account_of_its_own,
    full_pool_pauses_the_guest,
    statistics,
    guest_cannot_reach_the_hosts_loopback,
    guest_reaches_the_hosts_resolver,
];

/// `EX_CONFIG`, with which the launcher says that starting again would not help.
const REFUSED: Option<i32> = Some(78);

/// A guest cannot write its overlay's header, but whoever can write the pool could name any file of
/// the host as the base.
fn launcher_refuses_a_crafted_overlay() -> anyhow::Result<()> {
    let bench = QemuBench::new(&Shape::small())?;
    let overlay = bench.overlay()?;
    let status = Command::new(bench.host.bundle().qemu_img())
        .args(["rebase", "-u", "-F", "raw", "-b", "/etc/hostname"])
        .arg(&overlay)
        .status()?;
    ensure!(status.success(), "qemu-img failed");
    let (code, output) = bench.refused()?;
    ensure!(code == REFUSED, "exit code {code:?}: {output}");
    ensure!(output.contains("qcow2"), "it does not say why: {output}");
    Ok(())
}

/// Runs this case again as root of a namespace that has the accounts of VMs, because the launcher
/// changes its account only in system mode.
fn vmm_has_an_account_of_its_own() -> anyhow::Result<()> {
    const INSIDE: &str = "BERTH_CONFORMANCE_INSIDE";
    const SCRIPT: &str = "mount -t tmpfs none /var/lib && mount -t tmpfs none /run && exec \"$@\"";
    if std::env::var_os(INSIDE).is_some() {
        return in_system_mode();
    }
    let mut itself = Command::new(std::env::current_exe()?);
    itself
        .args(["qemu", "vmm_has_an_account_of_its_own"])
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

fn statistics() -> anyhow::Result<()> {
    let mut vm = running::<QemuBench>()?;
    match vm.request(VmmCommand::QueryStats)? {
        Ok(Ack::Stats(stats)) => ensure!(stats.block_read_bytes > 0, "nothing was read: {stats:?}"),
        other => bail!("{other:?}"),
    }
    vm.finish()
}
