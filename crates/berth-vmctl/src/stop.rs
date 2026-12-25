use std::{collections::VecDeque, time::Instant};

use anyhow::Context;
use berth_host::ctl::{
    CtlEvent,
    blocking::{CtlClient, Happening},
};
use berth_hostfx::{Paths, StopNote, read_stop_request, stop_of_run};
use berth_ops::{Effect, Saga, SagaIn, StopLadder, StopRung};
use berth_privd_proto::{LaunchStop, StopStep};
use berth_types::{Millis, VmId};
use berth_vmm_proto::{ClientRole, VmmCommand};

use crate::{
    account,
    vmm::{GLANCE, Process},
};

/// How long an answer to a single command may take.
const ANSWER: Millis = Millis(2_000);

pub fn run(paths: &Paths, vm: VmId) -> anyhow::Result<()> {
    // systemd calls this also after the VMM ended by itself.
    let Some(vmm) = Process::from_systemd()? else {
        return Ok(());
    };
    let (stop, note) = prepare(paths, &vm);
    account::enter(paths, &vm)?;
    let client =
        CtlClient::connect(paths, vm, ClientRole::Vmctl).context("connecting to the proxy")?;
    climb(
        StopLadder::new(vm, stop),
        &mut Running { client, vmm, note },
    );
    Ok(())
}

/// How long the guest may take, and where to note how the stop goes. Nothing here may end this program:
/// systemd would then end the VMM before the guest was asked.
fn prepare(paths: &Paths, vm: &VmId) -> (LaunchStop, Option<StopNote>) {
    let mut stop = stop_of_run(paths, vm);
    match read_stop_request(paths, vm) {
        Ok(asked) => stop.graceful = asked.map_or(stop.graceful, |asked| stop.graceful.min(asked)),
        Err(error) => eprintln!("berth-vmctl: cannot tell how long the stop may take: {error}"),
    }
    let note = StopNote::open(paths, vm)
        .inspect_err(|error| eprintln!("berth-vmctl: cannot note how the VM stops: {error}"));
    (stop, note.ok())
}

/// A VMM that is on its way out.
trait Vmm {
    fn send(&mut self, command: VmmCommand);
    /// What happens next, if anything does in this time.
    fn wait(&mut self, within: Millis) -> Option<SagaIn>;
    fn is_gone(&self) -> bool;
    fn kill(&self);
    /// Before it is done: afterwards the VMM may be gone, and this process with it.
    fn note(&mut self, step: StopStep);
}

struct Running {
    client: CtlClient,
    vmm: Process,
    note: Option<StopNote>,
}

impl Vmm for Running {
    fn send(&mut self, command: VmmCommand) {
        self.client.send(command, ANSWER);
    }

    fn wait(&mut self, within: Millis) -> Option<SagaIn> {
        match self.client.wait(within)? {
            Happening::Reply(reply) => Some(SagaIn::VmmReply(reply)),
            Happening::Event(CtlEvent::Event(event)) => Some(SagaIn::VmmEvent(event)),
            Happening::Event(_) => None,
        }
    }

    fn is_gone(&self) -> bool {
        self.vmm.is_gone()
    }

    fn kill(&self) {
        // Otherwise systemd would wait for the whole time of a stop again before it does this.
        self.vmm.kill();
    }

    fn note(&mut self, step: StopStep) {
        if let Some(Err(error)) = self.note.as_mut().map(|note| note.note(step)) {
            eprintln!("berth-vmctl: cannot note how the VM stops: {error}");
        }
    }
}

fn step_of(rung: StopRung) -> StopStep {
    match rung {
        StopRung::Quit => StopStep::Quit,
        StopRung::Kill => StopStep::Kill,
        StopRung::Agent | StopRung::Acpi | StopRung::AcpiAgain | StopRung::Waiting => {
            StopStep::Asked
        }
    }
}

/// Returns when the VMM is gone or was killed.
fn climb(mut ladder: StopLadder, vmm: &mut dyn Vmm) {
    let start = Instant::now();
    let now = || Millis(u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX));
    let mut inputs = VecDeque::from([SagaIn::Begin]);
    let mut wake = Millis(u64::MAX);
    let mut noted = None;
    while !vmm.is_gone() {
        let input = match inputs.pop_front() {
            Some(input) => input,
            None => match vmm.wait(wake.saturating_sub(now()).min(GLANCE)) {
                Some(input) => input,
                None if now() >= wake => SagaIn::Tick,
                None => continue,
            },
        };
        if matches!(input, SagaIn::Tick) {
            wake = Millis(u64::MAX);
        }
        let rung = ladder.rung();
        let effects = ladder.step(now(), input);
        let step = Some(step_of(ladder.rung()));
        if noted != step && !effects.is_empty() {
            step.into_iter().for_each(|step| vmm.note(step));
            noted = step;
        }
        for effect in effects {
            match effect {
                Effect::Vmm(command) => vmm.send(command),
                Effect::Wait(time) => wake = now().saturating_add(time),
                Effect::Host(_) => return vmm.kill(),
                Effect::Finish(_) => return,
                Effect::EnsureImage(_) | Effect::Render(_) | Effect::Journal(_) => {}
            }
        }
        if ladder.rung() != rung {
            eprintln!("stopping: {:?}", ladder.rung());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::BTreeMap, time::Duration};

    use berth_privd_proto::HostMode;
    use berth_types::UnixMillis;
    use berth_vmm_proto::{Ack, AgentCommand, StopMode};

    use super::*;

    /// Reacts to one command, and says nothing about its end.
    struct Guest {
        obeys: Option<VmmCommand>,
        heard: Vec<VmmCommand>,
        replies: VecDeque<SagaIn>,
        gone: bool,
        killed: Cell<bool>,
        noted: Vec<StopStep>,
    }

    impl Vmm for Guest {
        fn send(&mut self, command: VmmCommand) {
            self.gone |= Some(&command) == self.obeys.as_ref();
            self.heard.push(command);
            self.replies.push_back(SagaIn::VmmReply(Ok(Ack::Done)));
        }

        fn wait(&mut self, within: Millis) -> Option<SagaIn> {
            let reply = self.replies.pop_front();
            if reply.is_none() {
                std::thread::sleep(Duration::from_millis(within.0));
            }
            reply
        }

        fn is_gone(&self) -> bool {
            self.gone
        }

        fn kill(&self) {
            self.killed.set(true);
        }

        fn note(&mut self, step: StopStep) {
            self.noted.push(step);
        }
    }

    fn stop(obeys: Option<VmmCommand>, graceful: u64) -> (Guest, Duration) {
        let stop = LaunchStop {
            acpi: true,
            graceful: Millis(graceful),
            quit_grace: Millis(50),
        };
        let mut guest = Guest {
            obeys,
            heard: Vec::new(),
            replies: VecDeque::new(),
            gone: false,
            killed: Cell::new(false),
            noted: Vec::new(),
        };
        let start = Instant::now();
        let ladder = StopLadder::new(VmId::new(UnixMillis(1), [1; 10]), stop);
        climb(ladder, &mut guest);
        (guest, start.elapsed())
    }

    const AGENT: VmmCommand = VmmCommand::Agent(AgentCommand::Shutdown { reboot: false });
    const ACPI: VmmCommand = VmmCommand::Stop(StopMode::Acpi);
    const QUIT: VmmCommand = VmmCommand::Stop(StopMode::Quit);

    #[test]
    fn a_guest_is_asked_whatever_happened_to_the_records() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(HostMode::System, None, &BTreeMap::new())
            .unwrap()
            .under(root.path());
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        let request = paths.vm_record(&vm).join("stop");
        std::fs::create_dir_all(paths.vm_record(&vm).join("stopping")).unwrap();
        std::fs::write(&request, "700").unwrap();
        let (stop, note) = prepare(&paths, &vm);
        assert_eq!(stop.graceful, Millis(700));
        assert!(note.is_none());

        std::fs::write(&request, [0xff]).unwrap();
        let (stop, _) = prepare(&paths, &vm);
        assert_eq!(stop, stop_of_run(&paths, &vm));
        assert!(stop.graceful > Millis(700));
    }

    #[test]
    fn it_ends_with_the_vmm_even_when_nobody_reports_that() {
        for (obeys, expected) in [(AGENT, vec![AGENT]), (ACPI, vec![AGENT, ACPI])] {
            let (guest, _) = stop(Some(obeys), 60_000);
            assert_eq!((guest.heard, guest.killed.get()), (expected, false));
            assert_eq!(guest.noted, [StopStep::Asked]);
        }
    }

    #[test]
    fn a_deaf_guest_is_killed_in_time() {
        let (guest, took) = stop(None, 100);
        assert!(guest.killed.get());
        assert_eq!(guest.heard.first(), Some(&AGENT));
        assert_eq!(guest.heard.last(), Some(&QUIT));
        let all = [StopStep::Asked, StopStep::Quit, StopStep::Kill];
        assert_eq!(guest.noted, all);
        assert!(took >= Duration::from_millis(150));
        let (guest, _) = stop(None, 0);
        assert_eq!((guest.heard, guest.killed.get()), (vec![QUIT], true));
        assert_eq!(guest.noted, all[1..]);
    }
}
