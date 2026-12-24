//! What every backend must do. A case plays a short story with one VM, and the reference model of
//! `berth_vmm_proto` watches every message on the way.

use std::{
    io::Read,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure};
use berth_translate::{EndpointIn, campaign::Act};
use berth_types::{ImageFormat, Millis};
use berth_vmm_proto::{
    Ack, AgentEvent, ErrorKind, Hint, Observed, RunClass, StopCause, StopMode, VmmCommand,
    VmmEvent,
    model::{FaultClass, GuestAction},
};

use crate::bench::{Bench, Disk, Hardware, Shape, Vm, World};

pub type Case = fn() -> anyhow::Result<()>;

/// How long nothing may happen before a case believes that nothing will.
const QUIET: Millis = Millis(2_000);
/// For an answer of a guest that is up.
const ANSWER: Duration = Duration::from_secs(60);

macro_rules! catalogue {
    ($($case:ident),+ $(,)?) => {
        pub fn catalogue<B: Bench>() -> Vec<(&'static str, Case)> {
            vec![$((stringify!($case), $case::<B> as Case)),+]
        }
    };
}

catalogue![
    guest_waits_for_bringup,
    probe_tells_the_shape,
    hardware_is_as_declared,
    pause_stops_the_guest,
    asking_twice_changes_nothing,
    wrong_state_is_a_conflict,
    reset_boots_again,
    reset_wakes_a_paused_vm,
    reset_revives_a_hung_guest,
    guest_reset_keeps_the_vmm,
    repeated_command_runs_once,
    power_button_reaches_the_guest,
    hung_guest_ignores_the_power_button,
    quit_ends_a_running_vm,
    quit_ends_a_paused_vm,
    quit_ends_a_vm_that_never_ran,
    killed_vmm_is_reported,
    guest_poweroff_is_reported,
    guest_crash_is_reported,
    console_works_both_ways,
    controller_comes_back,
    vm_survives_a_cut_control_channel,
    vm_survives_garbage_on_the_control_channel,
    vm_survives_its_vsock_sidecar,
    nvram_and_identity_survive_a_restart,
    many_disks_and_a_nic,
    raw_base_and_read_only_disk,
];

pub fn running<B: Bench>() -> anyhow::Result<Vm<B>> {
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    vm.boots()?;
    Ok(vm)
}

fn observed<B: Bench>(vm: &mut Vm<B>) -> anyhow::Result<Observed> {
    vm.expect(VmmCommand::Probe, &Ack::Done)?;
    let last = vm.events().filter_map(|event| match event {
        VmmEvent::Observed(observed) => Some(observed.clone()),
        _ => None,
    });
    last.last()
        .ok_or_else(|| anyhow::anyhow!("a probe without an answer"))
}

fn expect_exit<B: Bench>(vm: &mut Vm<B>, expected: &StopCause) -> anyhow::Result<()> {
    let cause = vm.exit()?;
    ensure!(cause == *expected, "{cause:?} is not {expected:?}");
    vm.expect_state(RunClass::Exited)
}

fn count<B: Bench>(vm: &Vm<B>, matches: impl Fn(&VmmEvent) -> bool) -> usize {
    vm.events().filter(|event| matches(event)).count()
}

fn guest_waits_for_bringup<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::launch(&mut B::new(&Shape::small())?)?;
    vm.wait(QUIET)?;
    vm.expect_state(RunClass::Created)?;
    vm.expect(VmmCommand::Bringup, &Ack::BroughtUp)?;
    vm.expect_state(RunClass::Running)?;
    let boots = vm.boots()?;
    ensure!(boots == 1, "the guest ran before it should: {boots}");
    vm.finish()
}

fn probe_tells_the_shape<B: Bench>() -> anyhow::Result<()> {
    let mut bench = B::new(&Shape::small().with_nic())?;
    let mut vm = Vm::boot(&mut bench)?;
    let observed = observed(&mut vm)?;
    ensure!(observed.vmm_version.is_some(), "no version: {observed:?}");
    ensure!(
        observed.machine.as_ref() == Some(&bench.abi().machine),
        "another machine: {observed:?}"
    );
    for device in ["disk-d0", "nic-default"] {
        let found = observed.devices.iter().any(|slot| slot.as_str() == device);
        ensure!(found, "no {device}: {observed:?}");
    }
    vm.finish()
}

fn hardware_is_as_declared<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::new(&[Disk::Guest(ImageFormat::Qcow2), Disk::Blank]).with_nic();
    let mut bench = B::new(&shape)?;
    let mut vm = Vm::boot(&mut bench)?;
    // Firmware numbers the buses.
    vm.boots()?;
    let hardware = vm.hardware()?;
    let declared = Hardware::of(bench.abi());
    ensure!(
        hardware == declared,
        "the VMM has {hardware:#?}\nbut the VM was declared as {declared:#?}"
    );
    observed(&mut vm)?;
    vm.finish()
}

fn pause_stops_the_guest<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect_state(RunClass::Paused)?;
    vm.write(b"x")?;
    if vm.read_until("x", Duration::from_secs(1)).is_ok() {
        bail!("a paused guest answered");
    }
    vm.expect(VmmCommand::Resume, &Ack::Done)?;
    vm.expect_state(RunClass::Running)?;
    vm.read_until("x", ANSWER)?;
    vm.finish()
}

fn asking_twice_changes_nothing<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    vm.expect(VmmCommand::Bringup, &Ack::NoChange)?;
    vm.expect(VmmCommand::Resume, &Ack::NoChange)?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect(VmmCommand::Pause, &Ack::NoChange)?;
    vm.expect_state(RunClass::Paused)?;
    vm.finish()
}

fn wrong_state_is_a_conflict<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::launch(&mut B::new(&Shape::small())?)?;
    for command in [
        VmmCommand::Pause,
        VmmCommand::Reset,
        VmmCommand::Stop(StopMode::Acpi),
    ] {
        let what = format!("{command:?}");
        let reply = vm.request(command)?;
        let refused = reply
            .as_ref()
            .is_err_and(|error| matches!(error.kind, ErrorKind::Conflict { .. }));
        ensure!(refused, "{what} before the start: {reply:?}");
    }
    vm.expect_state(RunClass::Created)?;
    vm.expect(VmmCommand::Bringup, &Ack::BroughtUp)?;
    vm.finish()
}

fn reset_boots_again<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.expect(VmmCommand::Reset, &Ack::Done)?;
    vm.expect_state(RunClass::Running)?;
    boots_become(&mut vm, 2)?;
    vm.finish()
}

fn reset_wakes_a_paused_vm<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect(VmmCommand::Reset, &Ack::Done)?;
    vm.expect_state(RunClass::Running)?;
    boots_become(&mut vm, 2)?;
    vm.finish()
}

fn reset_revives_a_hung_guest<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.guest(GuestAction::Hang)?;
    vm.write(b"x")?;
    if vm.read_until("x", Duration::from_secs(1)).is_ok() {
        bail!("a hung guest answered");
    }
    vm.expect(VmmCommand::Reset, &Ack::Done)?;
    boots_become(&mut vm, 2)?;
    vm.finish()
}

fn guest_reset_keeps_the_vmm<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.guest(GuestAction::Reboot)?;
    boots_become(&mut vm, 2)?;
    let by_guest = VmmEvent::Hint(Hint::Reset {
        guest_initiated: true,
    });
    ensure!(
        count(&vm, |event| *event == by_guest) == 1,
        "no word of the reset: {}",
        vm.campaign.story()
    );
    vm.expect_state(RunClass::Running)?;
    vm.finish()
}

fn repeated_command_runs_once<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.expect(VmmCommand::Reset, &Ack::Done)?;
    vm.act(&Act::Repeat)?;
    boots_become(&mut vm, 2)?;
    vm.act(&Act::Repeat)?;
    vm.wait(QUIET)?;
    boots_become(&mut vm, 2)?;
    vm.finish()
}

fn power_button_reaches_the_guest<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.expect(VmmCommand::Stop(StopMode::Acpi), &Ack::Done)?;
    // The host only asked. The guest is what switched the machine off.
    expect_exit(&mut vm, &StopCause::GuestPoweroff)?;
    vm.finish()
}

fn hung_guest_ignores_the_power_button<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.guest(GuestAction::Hang)?;
    vm.wait(QUIET)?;
    vm.expect(VmmCommand::Stop(StopMode::Acpi), &Ack::Done)?;
    vm.wait(QUIET)?;
    vm.expect_state(RunClass::Stopping)?;
    let mode = StopMode::Quit;
    vm.expect(VmmCommand::Stop(mode), &Ack::Done)?;
    expect_exit(&mut vm, &StopCause::HostRequested { mode })?;
    vm.finish()
}

fn quits<B: Bench>(mut vm: Vm<B>) -> anyhow::Result<()> {
    let mode = StopMode::Quit;
    vm.expect(VmmCommand::Stop(mode), &Ack::Done)?;
    expect_exit(&mut vm, &StopCause::HostRequested { mode })?;
    vm.finish()
}

fn quit_ends_a_running_vm<B: Bench>() -> anyhow::Result<()> {
    quits(Vm::boot(&mut B::new(&Shape::small())?)?)
}

fn quit_ends_a_paused_vm<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    quits(vm)
}

fn quit_ends_a_vm_that_never_ran<B: Bench>() -> anyhow::Result<()> {
    quits(Vm::launch(&mut B::new(&Shape::small())?)?)
}

fn killed_vmm_is_reported<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    vm.act(&Act::Fault(FaultClass::KillVmm))?;
    expect_exit(&mut vm, &StopCause::Killed { signal: 9 })?;
    vm.finish()
}

fn guest_poweroff_is_reported<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.guest(GuestAction::Poweroff)?;
    expect_exit(&mut vm, &StopCause::GuestPoweroff)?;
    vm.finish()
}

fn guest_crash_is_reported<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.guest(GuestAction::Panic)?;
    let cause = vm.exit()?;
    ensure!(
        matches!(cause, StopCause::GuestPanic { .. }),
        "{cause:?} is not a crash"
    );
    vm.finish()
}

fn console_works_both_ways<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    let text = "The quick brown fox jumps over the lazy dog 0123456789";
    // The guest obeys some letters.
    let text: String = text.chars().filter(|c| !"prch?W".contains(*c)).collect();
    vm.write(text.as_bytes())?;
    vm.read_until(&text, ANSWER)?;
    vm.finish()
}

fn controller_comes_back<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    for _ in 0..3 {
        vm.kill_controller()?;
        vm.wait(Millis(100))?;
        let before = count(&vm, |event| matches!(event, VmmEvent::Observed(_)));
        vm.act(&Act::Reconnect)?;
        vm.until("the state for a new controller", |events| {
            let observed = events
                .iter()
                .filter(|event| matches!(event, VmmEvent::Observed(_)));
            observed.count() > before
        })?;
        vm.expect_state(RunClass::Running)?;
    }
    boots_become(&mut vm, 1)?;
    vm.finish()
}

fn vm_survives_a_cut_control_channel<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    vm.act(&Act::Fault(FaultClass::ControlDrop))?;
    observed(&mut vm)?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect(VmmCommand::Resume, &Ack::Done)?;
    boots_become(&mut vm, 1)?;
    vm.finish()
}

fn vm_survives_garbage_on_the_control_channel<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    let now = vm.campaign.now();
    vm.campaign.vmm().garble(now);
    vm.wait(QUIET)?;
    observed(&mut vm)?;
    vm.expect_state(RunClass::Running)?;
    boots_become(&mut vm, 1)?;
    vm.finish()
}

/// The proxy holds a connection to the guest's agent through the sidecar, which is how it notices.
fn vm_survives_its_vsock_sidecar<B: Bench>() -> anyhow::Result<()> {
    let mut vm = running::<B>()?;
    let mut channel = vm.campaign.vmm().vsock()?;
    channel.set_read_timeout(Some(Duration::from_millis(500)))?;
    ensure!(
        channel.read(&mut [0]).is_err(),
        "the channel closed before the sidecar did"
    );
    vm.campaign.vmm().kill_vsock_sidecar()?;
    channel.set_read_timeout(Some(ANSWER))?;
    let left = channel.read(&mut [0]);
    ensure!(
        matches!(left, Ok(0)),
        "nobody noticed the end of the sidecar: {left:?}"
    );
    vm.step(EndpointIn::Agent(AgentEvent::lost(
        "the vsock sidecar ended",
    )))?;
    vm.until("the loss of the channel", |events| {
        events
            .iter()
            .any(|event| matches!(event, VmmEvent::Agent(AgentEvent::Lost { .. })))
    })?;
    // A process that dies closes one descriptor after the other.
    let start = Instant::now();
    while vm.campaign.vmm().vsock().is_ok() {
        ensure!(
            start.elapsed() < ANSWER,
            "somebody still serves the channel"
        );
        vm.wait(Millis(20))?;
    }

    vm.wait(QUIET)?;
    observed(&mut vm)?;
    vm.expect_state(RunClass::Running)?;
    boots_become(&mut vm, 1)?;
    vm.expect(VmmCommand::Pause, &Ack::Done)?;
    vm.expect(VmmCommand::Resume, &Ack::Done)?;
    quits(vm)
}

fn nvram_and_identity_survive_a_restart<B: Bench>() -> anyhow::Result<()> {
    let mut bench = B::new(&Shape::small())?;
    let mut seen = Vec::new();
    for start in 1..=2 {
        let mut vm = Vm::boot(&mut bench)?;
        let boots = vm.boots()?;
        ensure!(boots == start, "boot {boots} on start {start}");
        let incarnation = vm.campaign.endpoint().runtime().incarnation;
        seen.push((incarnation, vm.hardware()?));
        observed(&mut vm)?;
        quits(vm)?;
    }
    ensure!(seen[0].0 != seen[1].0, "two starts have the same name");
    ensure!(seen[0].1 == seen[1].1, "the hardware changed: {seen:#?}");
    Ok(())
}

fn many_disks_and_a_nic<B: Bench>() -> anyhow::Result<()> {
    let mut disks = vec![Disk::Guest(ImageFormat::Qcow2)];
    disks.extend([Disk::Blank; 15]);
    let mut bench = B::new(&Shape::new(&disks).with_nic())?;
    let mut vm = Vm::boot(&mut bench)?;
    vm.boots()?;
    let hardware = vm.hardware()?;
    ensure!(hardware == Hardware::of(bench.abi()), "{hardware:#?}");
    observed(&mut vm)?;
    quits(vm)
}

fn raw_base_and_read_only_disk<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::new(&[Disk::Guest(ImageFormat::Raw), Disk::ReadOnly]);
    let mut vm = Vm::boot(&mut B::new(&shape)?)?;
    vm.boots()?;
    quits(vm)
}

/// The console may still carry answers from before a reset.
fn boots_become<B: Bench>(vm: &mut Vm<B>, expected: u8) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        let boots = vm.boots()?;
        if boots == expected {
            return Ok(());
        }
        ensure!(
            boots < expected && start.elapsed() < crate::bench::BOOT_TIME,
            "boot {boots} where {expected} was due"
        );
    }
}
