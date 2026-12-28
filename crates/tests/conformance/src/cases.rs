//! What every backend must do. A case plays a short story with one VM, and the reference model of
//! `roost_vmm_proto` watches every message on the way.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure};
use roost_caps::{Cap, Limits, Offer};
use roost_lower::{Lower, LowerInput, props};
use roost_spec::ResolvedVmSpec;
use roost_translate::campaign::Act;
use roost_types::{DeviceSlot, GiB, MiB, Millis, Name};
use roost_vmm_proto::{
    Ack, ErrorKind, Hint, Observed, RunClass, StopCause, StopMode, VmmCommand, VmmEvent,
    model::{FaultClass, GuestAction},
};

use crate::bench::{Bench, Disk, Hardware, LowerOf, Nesting, Shape, Vm, World, offer, report};

use roost_checks::lifecycle;

pub struct Case {
    pub contract: bool,
    pub name: &'static str,
    /// Besides what its VM needs. `capability::` cases look at what a backend refuses.
    pub needs: &'static [Cap],
    /// What it proves of a backend that passes. A case can need a capability on the way to something
    /// else, and say nothing about it.
    pub shows: &'static [Cap],
    /// Additional behavior is discoverable without expanding a focused `--cap` run.
    pub checks: &'static [&'static str],
    pub refuses: &'static [&'static str],
    /// `None` for a case that has no place to ask what the backend offers.
    pub shape: Option<fn(&Offer) -> Shape>,
    pub run: fn() -> anyhow::Result<()>,
}

impl Case {
    pub fn new(name: &'static str, needs: &'static [Cap], run: fn() -> anyhow::Result<()>) -> Self {
        Self {
            name,
            contract: false,
            needs,
            shows: &[],
            checks: &[],
            refuses: &[],
            shape: Some(|_| Shape::small()),
            run,
        }
    }

    fn contract(self) -> Self {
        Self {
            contract: true,
            ..self
        }
    }

    pub fn on(self, shape: fn(&Offer) -> Shape) -> Self {
        let shape = Some(shape);
        Self { shape, ..self }
    }

    pub fn shows(self, shows: &'static [Cap]) -> Self {
        Self { shows, ..self }
    }

    pub fn checks(self, checks: &'static [&'static str]) -> Self {
        Self { checks, ..self }
    }

    pub fn refuses(self, refuses: &'static [&'static str]) -> Self {
        Self { refuses, ..self }
    }

    /// Why it cannot run where the backend offers this.
    pub fn lacks(&self, offer: &Offer) -> Option<String> {
        let mut needs = self.needs.iter();
        if let Some(why) = needs.find_map(|cap| offer.has(*cap).err()) {
            return Some(why);
        }
        let refused = self.shape?(offer).refused(offer);
        (!refused.0.is_empty()).then(|| refused.to_string())
    }
}

/// How long nothing may happen before a case believes that nothing will.
pub const QUIET: Millis = Millis(2_000);
/// For an answer of a guest that is up.
pub const ANSWER: Duration = Duration::from_secs(60);

macro_rules! catalogue {
    ($($case:ident [$($cap:ident),*] $(as $kind:ident)? $(on $shape:ident)?
       $(shows [$($shown:ident),+])? $(checks [$($check:literal),+])? $(refuses [$($refusal:literal),+])?
    ),+ $(,)?) => {
        pub fn catalogue<B: Bench>() -> Vec<Case> {
            vec![$(
                Case::new(stringify!($case), &[$(Cap::$cap),*], $case::<B>)
                    $(.$kind())?
                    $(.on(Shape::$shape))?
                    $(.shows(&[$(Cap::$shown),+]))?
                    $(.checks(&[$($check),+]))?
                    $(.refuses(&[$($refusal),+]))?
            ),+]
        }
    };
}

catalogue![
    guest_waits_for_bringup [SerialConsole] checks ["lifecycle.bringup"],
    probe_tells_the_shape [] on of_each checks ["lifecycle.probe"],
    hardware_is_as_declared [SerialConsole] on of_each
        shows [DiskSerial, StableMac, SmbiosIdentity, VmGenId],
    pause_stops_the_guest [SerialConsole, Pause] shows [Pause],
    asking_twice_changes_nothing [Pause] checks ["lifecycle.bringup", "lifecycle.pause"],
    wrong_state_is_a_conflict [Pause, Reset, AcpiShutdown]
        refuses ["lifecycle.pause", "lifecycle.reset", "stop.acpi"],
    reset_boots_again [SerialConsole, Reset] shows [Reset],
    reset_wakes_a_paused_vm [SerialConsole, Pause, Reset] checks ["lifecycle.reset"],
    reset_revives_a_hung_guest [SerialConsole, Reset] checks ["lifecycle.reset"],
    guest_reset_keeps_the_vmm [SerialConsole, Reset] checks ["lifecycle.guest-reset"],
    repeated_command_runs_once [SerialConsole, Reset] checks ["lifecycle.reset"],
    power_button_reaches_the_guest [SerialConsole, AcpiShutdown] shows [AcpiShutdown],
    hung_guest_ignores_the_power_button [SerialConsole, AcpiShutdown] checks ["stop.acpi", "lifecycle.quit"],
    quit_ends_a_running_vm [] checks ["lifecycle.quit"],
    quit_ends_a_paused_vm [Pause] checks ["lifecycle.quit"],
    quit_ends_a_vm_that_never_ran [] checks ["lifecycle.quit"],
    killed_vmm_is_reported [] checks ["stop.cause.killed"],
    guest_poweroff_is_reported [SerialConsole, GuestShutdownEvent] shows [GuestShutdownEvent],
    guest_crash_is_reported [SerialConsole, GuestPanicEvent] shows [GuestPanicEvent],
    console_works_both_ways [SerialConsole] shows [SerialConsole],
    controller_comes_back [SerialConsole] shows [ReadoptAfterControllerCrash],
    vm_survives_a_cut_control_channel [SerialConsole, Pause] checks ["lifecycle.control"],
    vm_survives_garbage_on_the_control_channel [SerialConsole] checks ["lifecycle.control"],
    nvram_and_identity_survive_a_restart [SerialConsole] shows [BootUefi, PersistentNvram],
    as_many_devices_as_declared [SerialConsole] on largest checks ["abi.limits"],
    boots_from_the_disk_called_root [SerialConsole] on stranger_first checks ["boot.default-order"],
    boots_from_the_disk_that_the_spec_names [SerialConsole]
        on stranger_called_root shows [BootOrder],
    boots_from_the_disk_that_was_there_first [SerialConsole] on stranger_came_last checks ["boot.default-order"],
    guest_writes_only_where_it_may [SerialConsole] on with_and_without_writing shows [DiskOverlay, CloudInit],
    a_disk_grows_and_never_shrinks [SerialConsole, Reset, DiskGrow] on of_each
        shows [DiskGrow] refuses ["disk.grow"],
    guest_cannot_run_vms [SerialConsole, NestedOff] shows [NestedOff],
    guest_with_a_named_cpu_cannot_run_vms [SerialConsole, NestedOff] on named_cpu checks ["cpu.nested-off"],
    nested_guest_can_run_vms [SerialConsole] on nested shows [Nested],
    no_field_of_a_spec_is_ignored [] as contract shows [BootOrder, CpuModels],
    more_than_a_limit_is_refused [] as contract refuses ["abi.limits"],
];

pub fn running<B: Bench>() -> anyhow::Result<Vm<B>> {
    let mut vm = Vm::boot(&mut B::new(&Shape::small())?)?;
    vm.boots()?;
    Ok(vm)
}

pub fn observed<B: Bench>(vm: &mut Vm<B>) -> anyhow::Result<Observed> {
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
    let mut bench = B::new(&Shape::of_each(&offer::<B>()?))?;
    let mut vm = Vm::boot(&mut bench)?;
    let observed = observed(&mut vm)?;
    ensure!(observed.vmm_version.is_some(), "no version: {observed:?}");
    ensure!(
        observed.machine.as_ref() == Some(&bench.abi().machine),
        "another machine: {observed:?}"
    );
    let abi = bench.abi();
    for device in abi.disk_serials.keys().chain(abi.macs.keys()) {
        let found = observed.devices.contains(device);
        ensure!(found, "no {device}: {observed:?}");
    }
    vm.finish()
}

fn hardware_is_as_declared<B: Bench>() -> anyhow::Result<()> {
    let mut bench = B::new(&Shape::of_each(&offer::<B>()?))?;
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
    lifecycle::queued_input(&mut vm, "x", ANSWER, Vm::heard, |vm| {
        vm.expect(VmmCommand::Resume, &Ack::Done)?;
        vm.expect_state(RunClass::Running)
    })
    .map_err(|error| vm.explain(&error.to_string()))?;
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
    if vm.heard("x", Duration::from_secs(1))? {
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

pub fn quits<B: Bench>(mut vm: Vm<B>) -> anyhow::Result<()> {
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
    let text: String = text.chars().filter(|c| !"prch?WDV".contains(*c)).collect();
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

fn nvram_and_identity_survive_a_restart<B: Bench>() -> anyhow::Result<()> {
    let mut bench = B::new(&Shape::small())?;
    let nvram = offer::<B>()?.has(Cap::PersistentNvram);
    let mut start_vm = |start| {
        let mut vm = Vm::boot(&mut bench)?;
        let boots = vm.boots()?;
        // The guest counts in a UEFI variable.
        let expected = if nvram.is_ok() { start } else { 1 };
        ensure!(boots == expected, "boot {boots} on start {start}");
        let incarnation = vm.campaign.endpoint().runtime().incarnation;
        let hardware = vm.hardware()?;
        observed(&mut vm)?;
        quits(vm)?;
        Ok((incarnation, hardware))
    };
    lifecycle::restarted(start_vm(1)?, start_vm(2)?)
}

fn as_many_devices_as_declared<B: Bench>() -> anyhow::Result<()> {
    let offer = offer::<B>()?;
    let nics = offer.limits.max_nics;
    ensure!(
        nics < 2,
        "no case shows a VM with {nics} network interfaces"
    );
    let mut bench = B::new(&Shape::largest(&offer))?;
    let mut vm = Vm::boot(&mut bench)?;
    vm.boots()?;
    let hardware = vm.hardware()?;
    ensure!(hardware == Hardware::of(bench.abi()), "{hardware:#?}");
    observed(&mut vm)?;
    quits(vm)
}

fn boots_from_the_disk_called_root<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::stranger_first(&offer::<B>()?);
    let mut vm = Vm::boot(&mut B::new(&shape)?)?;
    boots_become(&mut vm, 1)?;
    quits(vm)
}

fn boots_from_the_disk_that_the_spec_names<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::stranger_called_root(&offer::<B>()?);
    let mut vm = Vm::boot(&mut B::new(&shape)?)?;
    boots_become(&mut vm, 1)?;
    quits(vm)
}

fn boots_from_the_disk_that_was_there_first<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::stranger_came_last(&offer::<B>()?);
    let mut vm = Vm::boot(&mut B::new(&shape)?)?;
    boots_become(&mut vm, 1)?;
    quits(vm)
}

fn guest_writes_only_where_it_may<B: Bench>() -> anyhow::Result<()> {
    let shape = Shape::with_and_without_writing(&offer::<B>()?);
    let mut vm = Vm::boot(&mut B::new(&shape)?)?;
    vm.boots()?;
    let read_only = shape.disks.iter().filter(|disk| **disk == Disk::ReadOnly);
    // The seed is a disk that nobody may change.
    let read_only = read_only.count() + 1;
    let expected = (shape.disks.len() + 1 - read_only, read_only);
    let found = vm.write_everywhere()?;
    ensure!(
        found == expected,
        "(written, not written): {found:?} instead of {expected:?}"
    );
    quits(vm)
}

fn a_disk_grows_and_never_shrinks<B: Bench>() -> anyhow::Result<()> {
    let mut bench = B::new(&Shape::of_each(&offer::<B>()?))?;
    let disks: Vec<_> = bench.abi().disk_serials.keys().cloned().collect();
    let grow = |vm: &mut Vm<B>, size: u64, expected: Ack| {
        disks.iter().try_for_each(|disk| {
            let (disk, size) = (disk.clone(), GiB(size));
            vm.expect(VmmCommand::GrowDisk { disk, size }, &expected)
        })
    };
    let sees = |vm: &mut Vm<B>, size: u64| {
        let found = vm.disk_sizes()?;
        ensure!(
            found == vec![GiB(size); disks.len()],
            "the guest finds {found:?} where {size} GiB were due"
        );
        Ok(())
    };
    let mut vm = Vm::launch(&mut bench)?;
    grow(&mut vm, 2, Ack::Done)?;
    vm.expect(VmmCommand::Bringup, &Ack::BroughtUp)?;
    vm.boots()?;
    sees(&mut vm, 2)?;
    grow(&mut vm, 3, Ack::Done)?;
    for size in [3, 1] {
        grow(&mut vm, size, Ack::NoChange)?;
    }
    // Firmware asks a disk for its size only when it starts.
    vm.expect(VmmCommand::Reset, &Ack::Done)?;
    boots_become(&mut vm, 2)?;
    sees(&mut vm, 3)?;
    let nowhere = VmmCommand::GrowDisk {
        disk: DeviceSlot::disk(&Name::default_project()),
        size: GiB(9),
    };
    let reply = vm.request(nowhere)?;
    let refused = (reply.as_ref()).is_err_and(|error| error.kind == ErrorKind::Refused);
    ensure!(refused, "a disk that is not there grew: {reply:?}");
    vm.finish()
}

/// The guest tries to use what the CPU may have for it, whatever the CPU says that it has.
fn guest_cannot_run_vms<B: Bench>() -> anyhow::Result<()> {
    cannot_run_vms::<B>(&Shape::small())
}

/// The model says itself what its CPU has, and many have virtualization.
fn guest_with_a_named_cpu_cannot_run_vms<B: Bench>() -> anyhow::Result<()> {
    cannot_run_vms::<B>(&Shape::named_cpu(&offer::<B>()?))
}

fn cannot_run_vms<B: Bench>(shape: &Shape) -> anyhow::Result<()> {
    let mut vm = Vm::boot(&mut B::new(shape)?)?;
    vm.boots()?;
    let nesting = vm.nesting()?;
    ensure!(nesting == Nesting::default(), "{nesting:?}");
    // It got over the faults.
    boots_become(&mut vm, 1)?;
    vm.finish()
}

fn nested_guest_can_run_vms<B: Bench>() -> anyhow::Result<()> {
    let mut vm = Vm::boot(&mut B::new(&Shape::nested(&offer::<B>()?))?)?;
    vm.boots()?;
    let nesting = vm.nesting()?;
    let [amd, intel] = nesting.shown;
    ensure!(
        nesting.shown == nesting.works && amd != intel,
        "{nesting:?}"
    );
    boots_become(&mut vm, 1)?;
    vm.finish()
}

/// Also covers what no guest here looks at, such as the order of the disks.
fn no_field_of_a_spec_is_ignored<B: Bench>() -> anyhow::Result<()> {
    let ignored = props::every_field_counts::<LowerOf<B>>(&B::facts()?);
    ignored.map_err(|fields| anyhow!(fields))
}

fn more_than_a_limit_is_refused<B: Bench>() -> anyhow::Result<()> {
    let facts = B::facts()?;
    let Limits {
        max_vcpus,
        max_memory,
        max_disks,
        max_nics,
    } = report::<B>()?.limits;
    let example = || props::example(facts.host.arch);
    let mut over = Vec::new();
    // Nobody can ask for more than the largest number there is.
    if let Some(vcpus) = max_vcpus.checked_add(1) {
        let spec = ResolvedVmSpec { vcpus, ..example() };
        over.push(("cpu.vcpus", spec));
    }
    if let Some(memory) = max_memory.0.checked_add(1).map(MiB) {
        let spec = ResolvedVmSpec {
            memory,
            ..example()
        };
        over.push(("memory.mib", spec));
    }
    if let Some(count) = max_disks.checked_add(1) {
        let mut spec = example();
        spec.disks = vec![spec.disks[0].clone(); count.into()];
        over.push(("disks", spec));
    }
    if let Some(count) = max_nics.checked_add(1) {
        let mut spec = example();
        spec.nics = vec![spec.nics[0].clone(); count.into()];
        over.push(("nics", spec));
    }
    for (field, spec) in over {
        let input = LowerInput {
            spec: &spec,
            facts: &facts,
        };
        let refused = LowerOf::<B>::lower(&input).err().unwrap_or_default();
        let names_it = refused.0.iter().any(|why| why.path == field);
        ensure!(
            names_it,
            "{field} is over the limit, and that is what it said: {refused}"
        );
    }
    Ok(())
}

/// The console may still carry answers from before a reset.
pub fn boots_become<B: Bench>(vm: &mut Vm<B>, expected: u8) -> anyhow::Result<()> {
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
