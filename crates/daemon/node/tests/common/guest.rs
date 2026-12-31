//! A VM that runs, whose proxy and agent say what a test wants.

use std::{sync::Arc, time::Instant};

use roost_api::{OpKind, Operation, ProblemCode, VmIdle};
use roost_service::{Clock, StreamRequest, VmStream};
use roost_spec::VmPhase;
use roost_types::{GuestActivity, Incarnation, Millis, VmId, VmUse};
use roost_vmm_proto::{
    Ack, AgentCommand, AgentEvent, AgentRefusal, BackendError, CmdId, FromBackend, Hint, Observed,
    PortEvent, RunState, ToBackend, VmmCommand, VmmEvent,
};
use serde_json::{Value, json};
use tokio::net::UnixStream;

use super::{Gate, Node, Proxy, World, id, is_look, report};

pub const NOBODY: GuestActivity = GuestActivity {
    logged_in: false,
    inhibited: false,
};
/// Less than what one look may add.
pub const STEP: Millis = Millis(4_000);
/// The node takes itself for deaf if it does not look for longer than half a minute.
const BETWEEN_LOOKS: Millis = Millis(20_000);

/// The shortest that a spec may have.
pub const IDLE_TIMEOUT: Millis = Millis(300_000);

/// A VM that runs, and its proxy.
pub struct Guest<'a> {
    pub world: &'a World,
    pub node: &'a Node,
    pub vm: VmId,
    pub proxy: Proxy,
}

impl<'a> Guest<'a> {
    /// The node has heard nothing yet of what goes on in it.
    pub async fn start(world: &'a World, node: &'a Node, spec: Value) -> Self {
        let vm = id(&node.create("web", spec).await);
        let vm = id(&node.settled(vm, VmPhase::Running).await);
        let proxy = connected(world, vm).await;
        Self {
            world,
            node,
            vm,
            proxy,
        }
    }

    /// The node knows that nobody uses it.
    pub async fn quiet(world: &'a World, node: &'a Node) -> Self {
        let mut guest = Self::start(world, node, json!({})).await;
        guest.tell_all().await;
        guest
    }

    /// One that is stopped once nobody has used it for [`IDLE_TIMEOUT`], and nobody does.
    pub async fn unused(world: &'a World, node: &'a Node) -> Self {
        Self::unused_with(world, node, json!({})).await
    }

    pub async fn unused_with(world: &'a World, node: &'a Node, spec: Value) -> Self {
        let mut guest = Self::start(world, node, spec).await;
        let idle = IDLE_TIMEOUT.0 / 1_000;
        node.lives(
            guest.vm,
            json!({ "idleTimeoutSeconds": idle, "keepStoppedSeconds": 3_600 }),
        )
        .await;
        guest.tell_all().await;
        guest
    }

    pub async fn tell_all(&mut self) {
        self.is_in(RunState::Running).await;
        self.ready().await;
        self.reports(Some(NOBODY)).await;
        self.ports(PortEvent::Watched).await;
        self.cannot_tell("less than two minutes").await;
        for _ in 0..2 {
            self.passes(Millis(60_000)).await;
            self.reports(Some(NOBODY)).await;
        }
        self.counts().await;
    }

    /// Its guest ends by itself, and the node starts it again.
    pub async fn crashes(&mut self) {
        let Self {
            world, node, vm, ..
        } = *self;
        let first = self.run().await;
        world.host.fake.exit(&vm, 1).unwrap();
        let ends = Proxy::serve(world, vm);
        let up = async {
            node.eventually("the VM waits for its restart", async || {
                node.vm(vm).await.status.restart_at.map(drop)
            })
            .await;
            world.clock.pass(Millis(2_000));
            node.eventually("the VM is up again", async || {
                let status = node.vm(vm).await.status;
                (status.incarnation.is_some_and(|run| run != first)).then_some(())
            })
            .await;
        };
        (self.proxy, ()) = tokio::join!(ends, up);
        self.proxy.next().await;
    }

    /// More than the node may miss of the use of a port.
    pub async fn half_a_minute_passes(&self) {
        for _ in 0..9 {
            self.passes(STEP).await;
        }
    }

    pub async fn is_in(&mut self, state: RunState) {
        let run = self.run().await;
        let observed = Observed::new(state, run);
        self.proxy.tell(VmmEvent::Observed(observed)).await;
    }

    pub async fn run(&self) -> Incarnation {
        self.node.vm(self.vm).await.status.incarnation.unwrap()
    }

    /// Its agent hears the keys and the name of the guest first.
    pub async fn ready(&mut self) {
        let ready = AgentEvent::ready("1.0", "boot");
        self.proxy.tell(VmmEvent::Agent(ready)).await;
        let ToBackend::Cmd { id, .. } = self.proxy.next().await else {
            panic!("not a command");
        };
        let result = Ok(Ack::Done);
        self.proxy.send(&FromBackend::Ack { id, result }).await;
    }

    pub async fn reports(&mut self, activity: Option<GuestActivity>) {
        let mut report = report("root");
        report.activity = activity;
        let event = VmmEvent::Agent(AgentEvent::report(report));
        self.proxy.tell(event).await;
    }

    pub async fn ports(&mut self, event: PortEvent) {
        self.proxy.tell(VmmEvent::Ports(event)).await;
    }

    /// Time passes, and the node goes on looking at the VM.
    pub async fn passes(&self, mut time: Millis) {
        while time > Millis(0) {
            let step = time.min(BETWEEN_LOOKS);
            self.world.clock.pass(step);
            self.world.host.looked().await;
            time = time.saturating_sub(step);
        }
    }

    /// The same while its agent says that nobody needs it.
    pub async fn goes_unused(&mut self, mut time: Millis) {
        while time > Millis(0) {
            let step = time.min(Millis(60_000));
            self.reports(Some(NOBODY)).await;
            for _ in 0..step.0.div_ceil(STEP.0) {
                self.passes(STEP).await;
            }
            time = time.saturating_sub(step);
        }
    }

    /// Nobody has used it for so long that one more [`STEP`] is enough. The clock goes on by itself as
    /// well, so this comes no closer than it has to.
    pub async fn is_nearly_left(&mut self) {
        let enough = (IDLE_TIMEOUT.0 - STEP.0) / 1_000;
        loop {
            let missing = enough.saturating_sub(self.shown().await.unused_seconds);
            if missing == 0 {
                return;
            }
            self.reports(Some(NOBODY)).await;
            self.passes(Millis(missing * 1_000).min(STEP)).await;
        }
    }

    /// The node has decided to ask its guest to shut down, and does so when the gate opens.
    pub async fn is_about_to_be_asked(&mut self) -> Arc<Gate> {
        self.is_nearly_left().await;
        let mut gate = self.world.host.hold_a_look().await;
        while self.node.vm(self.vm).await.status.lock.is_none() {
            self.world.clock.pass(STEP);
            let next = self.world.host.hold_next(is_look);
            gate.open.notify_one();
            next.reached.notified().await;
            gate = next;
        }
        assert_eq!(self.idle_stop().await.steps, []);
        gate
    }

    /// Nobody has used it for so long that its guest was asked to shut down.
    pub async fn is_asked(&mut self) -> CmdId {
        self.asked_after().await.1
    }

    /// Also returns how much time has passed until then.
    pub async fn asked_after(&mut self) -> (Millis, CmdId) {
        let (world, since) = (self.world, self.world.clock.monotonic());
        let mut steps = 0..=IDLE_TIMEOUT.0 / STEP.0;
        let question = loop {
            assert!(steps.next().is_some(), "nobody asks");
            self.reports(Some(NOBODY)).await;
            world.clock.pass(STEP);
            // The node does not wait long for the answer, and its timers hurry until it has looked.
            tokio::select! {
                biased;
                question = self.proxy.next() => break question,
                () = world.host.looked() => {}
            }
        };
        let id = match question {
            ToBackend::Cmd {
                id,
                cmd: VmmCommand::Agent(AgentCommand::ShutdownIfUnused),
                ..
            } => id,
            other => panic!("{other:?}"),
        };
        // The clock goes on by itself as well, which makes seconds on a busy machine.
        let waited = world.clock.monotonic().saturating_sub(since);
        (waited, id)
    }

    /// It says nothing when it is asked to shut down, and runs on. Somebody may use it meanwhile.
    pub async fn hangs(&mut self, is_used: bool) {
        let id = self.is_asked().await;
        let operation = self.idle_stop().await;
        let silent = BackendError::guest_unresponsive("it does not answer");
        self.answers(id, Err(silent)).await;
        self.goes_unused(Millis(20_000)).await;
        if is_used {
            self.ports(PortEvent::Used).await;
        }
        self.goes_unused(Millis(72_000)).await;
        let problem = self.node.finished(&operation).await.error.unwrap();
        assert_eq!(problem.code, ProblemCode::Timeout);
    }

    /// It is asked to shut down and says no.
    pub async fn refuses(&mut self) {
        let id = self.is_asked().await;
        let operation = self.idle_stop().await;
        let no = BackendError::agent_refused(AgentRefusal::NotAllowed, "not now");
        self.answers(id, Err(no)).await;
        assert!(self.node.finished(&operation).await.error.is_some());
    }

    pub async fn answers(&mut self, id: CmdId, result: Result<Ack, BackendError>) {
        self.proxy.send(&FromBackend::Ack { id, result }).await;
    }

    /// The operation that asks its guest to shut down.
    pub async fn idle_stop(&self) -> Operation {
        let all = self.node.vms.operations(&self.node.admin()).await.unwrap();
        let mut stops = all.into_iter().filter(|op| op.kind == OpKind::Stop);
        let lock = self.node.vm(self.vm).await.status.lock.unwrap();
        assert_eq!(lock.reason, "idle");
        stops.find(|op| op.id == lock.operation).unwrap()
    }

    /// Its guest shuts down.
    pub async fn goes_down(&mut self) {
        self.proxy.tell(poweroff()).await;
        self.world.host.fake.exit(&self.vm, 0).unwrap();
    }

    pub async fn shown(&self) -> VmIdle {
        self.node.vm(self.vm).await.status.idle.unwrap()
    }

    pub async fn last_use(&self) -> Option<VmUse> {
        self.shown().await.last_use.map(|last| last.by)
    }

    /// Waits until the node knows what the proxy told it and has looked at the VM.
    pub async fn hears(&self, what: &str, is_so: impl Fn(&VmIdle) -> bool) -> VmIdle {
        let since = Instant::now();
        loop {
            let shown = self.shown().await;
            if is_so(&shown) {
                return shown;
            }
            assert!(since.elapsed().as_secs() < 30, "never {what}: {shown:?}");
            self.world.host.looked().await;
        }
    }

    pub async fn cannot_tell(&self, why: &str) -> VmIdle {
        let tells = |idle: &VmIdle| {
            let still = idle.stands_still.as_ref();
            still.is_some_and(|still| still.contains(why))
        };
        self.hears(why, tells).await
    }

    /// The node cannot tell whether somebody uses the VM, and says why.
    pub async fn stands_still(&self, why: &str) {
        let before = self.cannot_tell(why).await;
        self.passes(STEP).await;
        assert_eq!(self.shown().await, before);
    }

    /// Returns for how long nobody has used the VM.
    pub async fn counts(&self) -> u64 {
        let can_tell = |idle: &VmIdle| idle.stands_still.is_none();
        let before = self.hears("can tell", can_tell).await.unused_seconds;
        for _ in 0..3 {
            self.passes(STEP).await;
        }
        let after = self.shown().await;
        assert_eq!(after.stands_still, None);
        assert!(after.unused_seconds >= before + 12, "{before} {after:?}");
        after.unused_seconds
    }

    /// The count began afresh, and not much time has passed on the clock of the host since.
    pub async fn starts_over(&self) {
        let is_low = |idle: &VmIdle| idle.unused_seconds < 12;
        self.hears("starts over", is_low).await;
    }

    pub async fn is_used_by(&self, by: VmUse) {
        let is_last = |idle: &VmIdle| idle.last_use.is_some_and(|last| last.by == by);
        self.hears("saw the use", is_last).await;
        self.starts_over().await;
    }

    pub async fn stays_in_use_by(&self, by: VmUse) {
        for _ in 0..4 {
            self.passes(STEP).await;
            let shown = self.shown().await;
            assert_eq!(shown.last_use.map(|last| last.by), Some(by));
            assert_eq!((shown.unused_seconds, shown.stands_still), (0, None));
        }
    }

    /// Opens a stream that the proxy knows of.
    pub async fn open(&mut self, request: StreamRequest) -> (VmStream, UnixStream) {
        let permit = self.node.on(request.op(), self.vm).await;
        let opens = async {
            let ToBackend::Cmd { id, cmd, .. } = self.proxy.next().await else {
                panic!("not a command");
            };
            let VmmCommand::OpenStream { stream, .. } = cmd else {
                panic!("not a stream: {cmd:?}");
            };
            let result = Ok(Ack::Stream(stream));
            let ack = FromBackend::Ack { id, result };
            self.proxy.offer(self.world, &ack).await
        };
        let (stream, guest) = tokio::join!(self.node.vms.stream(&permit, request), opens);
        (stream.unwrap(), guest)
    }
}

pub async fn connected(world: &World, vm: VmId) -> Proxy {
    let mut proxy = Proxy::serve(world, vm).await;
    let policy = proxy.next().await;
    assert!(matches!(policy, ToBackend::GuestPolicy(_)), "{policy:?}");
    proxy
}

/// What the VMM says of a guest that shuts down.
pub fn poweroff() -> VmmEvent {
    VmmEvent::Hint(Hint::GuestShutdown {
        guest_initiated: true,
        reason: None,
    })
}

pub fn exec() -> StreamRequest {
    StreamRequest::Exec(serde_json::from_value(json!({ "argv": ["true"] })).unwrap())
}
