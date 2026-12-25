use std::{collections::VecDeque, time::Instant};

use anyhow::Context;
use berth_host::ctl::{
    CtlEvent,
    blocking::{CtlClient, Happening},
};
use berth_hostfx::{Paths, current_launch, read_launch, read_start, read_stop_request};
use berth_ops::{Effect, Saga, SagaIn, StopLadder};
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
    // The VM stops the way it was started, whatever has been applied since.
    let launch = match read_start(paths, &vm)? {
        Some(start) => read_launch(paths, &vm, start.generation)?,
        None => None,
    };
    let launch = match launch {
        Some(launch) => launch,
        None => current_launch(paths, &vm)?.context("the VM is not defined")?,
    };
    let mut stop = launch.stop;
    if let Some(asked) = read_stop_request(paths, &vm)? {
        stop.graceful = stop.graceful.min(asked);
    }
    account::enter(paths, &vm)?;
    let client =
        CtlClient::connect(paths, vm, ClientRole::Vmctl).context("connecting to the proxy")?;
    climb(StopLadder::new(vm, stop), &mut Running { client, vmm });
    Ok(())
}

/// A VMM that is on its way out.
trait Vmm {
    fn send(&mut self, command: VmmCommand);
    /// What happens next, if anything does in this time.
    fn wait(&mut self, within: Millis) -> Option<SagaIn>;
    fn is_gone(&self) -> bool;
    fn kill(&self);
}

struct Running {
    client: CtlClient,
    vmm: Process,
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
}

/// Returns when the VMM is gone or was killed.
fn climb(mut ladder: StopLadder, vmm: &mut dyn Vmm) {
    let start = Instant::now();
    let now = || Millis(u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX));
    let mut inputs = VecDeque::from([SagaIn::Begin]);
    let mut wake = Millis(u64::MAX);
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
        for effect in ladder.step(now(), input) {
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
    use std::{cell::Cell, time::Duration};

    use berth_privd_proto::LaunchStop;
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
    }

    fn stop(obeys: Option<VmmCommand>, graceful: u64) -> (Vec<VmmCommand>, bool, Duration) {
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
        };
        let start = Instant::now();
        let ladder = StopLadder::new(VmId::new(UnixMillis(1), [1; 10]), stop);
        climb(ladder, &mut guest);
        (guest.heard, guest.killed.get(), start.elapsed())
    }

    const AGENT: VmmCommand = VmmCommand::Agent(AgentCommand::Shutdown { reboot: false });
    const ACPI: VmmCommand = VmmCommand::Stop(StopMode::Acpi);
    const QUIT: VmmCommand = VmmCommand::Stop(StopMode::Quit);

    #[test]
    fn it_ends_with_the_vmm_even_when_nobody_reports_that() {
        for (obeys, expected) in [(AGENT, vec![AGENT]), (ACPI, vec![AGENT, ACPI])] {
            let (heard, killed, _) = stop(Some(obeys), 60_000);
            assert_eq!((heard, killed), (expected, false));
        }
    }

    #[test]
    fn a_deaf_guest_is_killed_in_time() {
        let (heard, killed, took) = stop(None, 100);
        assert!(killed);
        assert_eq!(heard.first(), Some(&AGENT));
        assert_eq!(heard.last(), Some(&QUIT));
        assert!(took >= Duration::from_millis(150));
        let (heard, killed, _) = stop(None, 0);
        assert_eq!((heard, killed), (vec![QUIT], true));
    }
}
