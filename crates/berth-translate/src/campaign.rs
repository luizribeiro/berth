//! Lives through a made-up story with an endpoint and its VMM, in virtual time, while the reference
//! model watches.

use std::{
    collections::BTreeSet,
    fmt::{self, Write},
};

use berth_caps::CapReport;
use berth_types::{Epoch, Millis};
use berth_vmm_proto::{
    Ack, AgentCommand, ClientRole, CmdId, CmdIds, FrameDecoder, FromBackend, Message, PROTO,
    StreamId, ToBackend, VmmCommand, VmmEvent, encode,
    model::{Checker, FaultClass, GuestAction, Input, Observation, Violation, validate},
};

use crate::{
    CodecIn, CodecOut, EndpointIn, EndpointOut, FdToken, InProcess, SessionId, Translate, Vmm,
};

/// Lets the test play the guest and break things.
pub trait Simulation<T: Translate>: Vmm<T> {
    /// A guest that does not run acts as soon as it does.
    fn guest(&mut self, now: Millis, action: GuestAction);
    /// Never `KillController`.
    fn fault(&mut self, now: Millis, fault: FaultClass);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// The stream of an `OpenStream` or `CloseStream`, and the command of a `Cancel`, are chosen by
    /// the campaign.
    Command(VmmCommand),
    /// Sends the last command again, with the same id.
    Repeat,
    Guest(GuestAction),
    Fault(FaultClass),
    /// A controller attaches, in place of the old one if there is one.
    Reconnect,
    Wait(Millis),
}

#[derive(Debug)]
pub struct Failure {
    pub problem: String,
    /// Everything that was sent and seen.
    pub story: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\n{}", self.problem, self.story)
    }
}

/// Longer than every timeout together.
const PATIENCE: Millis = Millis(10 * 60 * 1000);
const MAX_STEPS_PER_INSTANT: u32 = 10_000;

pub struct Campaign<T: Translate, V> {
    machine: InProcess<T, V>,
    checker: Checker,
    now: Millis,
    /// Of the controller that is attached.
    session: Option<SessionId>,
    sessions: u64,
    ids: CmdIds,
    last: Option<(CmdId, VmmCommand)>,
    streams: u32,
    /// Descriptors that the endpoint has and must hand out or drop.
    fds: BTreeSet<FdToken>,
    next_fd: u32,
    log: Vec<(Epoch, u64, VmmEvent)>,
    story: String,
}

impl<T: Translate, V: Simulation<T>> Campaign<T, V> {
    pub fn new(machine: InProcess<T, V>, report: &CapReport) -> Self {
        Self {
            machine,
            checker: Checker::new(report),
            now: Millis(0),
            session: None,
            sessions: 0,
            ids: CmdIds::starting_at(0),
            last: None,
            streams: 0,
            fds: BTreeSet::new(),
            next_fd: 0,
            log: Vec::new(),
            story: String::new(),
        }
    }

    /// Attaches a controller, plays every act, and then waits for everything that is still due.
    pub fn run(mut self, acts: &[Act]) -> Result<Vec<(Epoch, u64, VmmEvent)>, Failure> {
        let result = self.play(acts);
        result.map_err(|problem| Failure {
            problem,
            story: std::mem::take(&mut self.story),
        })?;
        Ok(self.log)
    }

    fn play(&mut self, acts: &[Act]) -> Result<(), String> {
        self.act(&Act::Reconnect)?;
        for act in acts {
            self.act(act)?;
        }
        if self.session.is_none() {
            self.act(&Act::Reconnect)?;
        }
        self.wait(PATIENCE)?;
        let explain = |violation: Violation| violation.to_string();
        self.checker.settle().map_err(explain)?;
        validate(&self.log).map_err(explain)?;
        if self.fds.is_empty() {
            Ok(())
        } else {
            Err(format!("the endpoint keeps descriptors: {:?}", self.fds))
        }
    }

    fn act(&mut self, act: &Act) -> Result<(), String> {
        let _ = writeln!(self.story, "{:>8} act    {act:?}", self.now.0);
        match act {
            Act::Command(command) => {
                let command = self.complete(command);
                let id = self.ids.allocate();
                if self.session.is_some() {
                    self.last = Some((id, command.clone()));
                }
                self.command(id, command)
            }
            Act::Repeat => match self.last.clone() {
                Some((id, command)) => self.command(id, command),
                None => Ok(()),
            },
            Act::Guest(action) => {
                self.checker.input(&Input::Guest(*action));
                self.machine.vmm().guest(self.now, *action);
                self.step(EndpointIn::Tick)
            }
            Act::Fault(FaultClass::KillController) => self.leave(),
            Act::Fault(fault) => {
                self.checker.input(&Input::Fault(*fault));
                self.machine.vmm().fault(self.now, *fault);
                self.step(EndpointIn::Tick)
            }
            Act::Reconnect => {
                self.leave()?;
                self.checker.input(&Input::Reconnect);
                self.sessions += 1;
                let session = SessionId(self.sessions);
                self.session = Some(session);
                self.step(EndpointIn::Attached {
                    session,
                    roles: [ClientRole::Controller].into(),
                })?;
                self.send(&ToBackend::Hello {
                    proto: PROTO,
                    client: ClientRole::Controller,
                })
            }
            Act::Wait(time) => self.wait(*time),
        }
    }

    fn complete(&mut self, command: &VmmCommand) -> VmmCommand {
        match command {
            VmmCommand::OpenStream { kind, .. } => {
                self.streams += 1;
                VmmCommand::OpenStream {
                    stream: StreamId(self.streams),
                    kind: kind.clone(),
                }
            }
            VmmCommand::CloseStream { .. } => VmmCommand::CloseStream {
                stream: StreamId(self.streams),
            },
            VmmCommand::Cancel { .. } => VmmCommand::Cancel {
                cmd: self.last.as_ref().map_or(CmdId(0), |(id, _)| *id),
            },
            command => command.clone(),
        }
    }

    fn command(&mut self, id: CmdId, cmd: VmmCommand) -> Result<(), String> {
        if self.session.is_none() {
            return Ok(());
        }
        self.checker.input(&Input::Cmd(id, cmd.clone()));
        self.send(&ToBackend::Cmd {
            id,
            vm: self.machine.endpoint().runtime().vm,
            timeout: None,
            cmd,
        })
    }

    fn leave(&mut self) -> Result<(), String> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        self.checker
            .input(&Input::Fault(FaultClass::KillController));
        self.step(EndpointIn::Detached(session))
    }

    fn send(&mut self, message: &ToBackend) -> Result<(), String> {
        let Some(session) = self.session else {
            return Ok(());
        };
        let message = through_the_wire(message, 0)?;
        self.step(EndpointIn::Frame(session, &message))
    }

    fn wait(&mut self, time: Millis) -> Result<(), String> {
        let end = self.now.saturating_add(time);
        let mut steps = 0;
        while let Some(at) = self.machine.poll_timeout().filter(|at| *at <= end) {
            steps = if at > self.now { 0 } else { steps + 1 };
            if steps > MAX_STEPS_PER_INSTANT {
                return Err("the endpoint asks for the same tick again and again".into());
            }
            self.now = self.now.max(at);
            self.step(EndpointIn::Tick)?;
        }
        self.now = end;
        Ok(())
    }

    fn step(&mut self, input: EndpointIn<'_, CodecIn<T>>) -> Result<(), String> {
        let mut outputs = Vec::new();
        self.machine.handle(self.now, input, &mut outputs);
        let mut reactions = Vec::new();
        for output in outputs {
            reactions.extend(self.output(output)?);
        }
        reactions
            .into_iter()
            .try_for_each(|reaction| self.step(reaction))
    }

    /// Returns what the shell would answer.
    fn output(
        &mut self,
        output: EndpointOut<CodecOut<T>>,
    ) -> Result<Option<EndpointIn<'static, CodecIn<T>>>, String> {
        match output {
            EndpointOut::Frame {
                session,
                frame,
                fds,
            } => {
                if Some(session) != self.session {
                    return Err(format!("a message to a client that is gone: {frame:?}"));
                }
                for fd in &fds {
                    self.release(*fd)?;
                }
                let frame = through_the_wire(&*frame, fds.len())?;
                self.observe(frame)?;
                Ok(None)
            }
            EndpointOut::DropFd(fd) => {
                self.release(fd)?;
                Ok(None)
            }
            EndpointOut::Dial { stream, .. } | EndpointOut::AgentStream { stream, .. } => {
                self.next_fd += 1;
                let fd = FdToken(self.next_fd);
                self.fds.insert(fd);
                Ok(Some(EndpointIn::Opened(stream, Ok(fd))))
            }
            EndpointOut::AgentCommand(call, command) => {
                if matches!(command, AgentCommand::Shutdown { reboot: false }) {
                    self.machine.vmm().guest(self.now, GuestAction::Poweroff);
                }
                Ok(Some(EndpointIn::AgentReply(call, Ok(Ack::Done))))
            }
            EndpointOut::CloseSession(_) => Err("the endpoint turned its controller away".into()),
            EndpointOut::Native { .. } | EndpointOut::Reconnect { .. } => {
                Err("a message for the VMM came out".into())
            }
            EndpointOut::CloseStream(_)
            | EndpointOut::GuestPolicy(_)
            | EndpointOut::RecordHint(_) => Ok(None),
        }
    }

    fn release(&mut self, fd: FdToken) -> Result<(), String> {
        if self.fds.remove(&fd) {
            Ok(())
        } else {
            Err(format!("{fd:?} was handed out twice"))
        }
    }

    fn observe(&mut self, frame: FromBackend) -> Result<(), String> {
        let observation = match frame {
            FromBackend::Ack { id, result } => Observation::Reply(id, result),
            FromBackend::Event {
                epoch, seq, event, ..
            } => {
                self.log.push((epoch, seq, event.clone()));
                Observation::Event(event)
            }
            _ => return Ok(()),
        };
        let _ = writeln!(self.story, "{:>8} saw    {observation:?}", self.now.0);
        self.checker
            .observe(&observation)
            .map_err(|violation| violation.to_string())
    }
}

fn through_the_wire<M: Message>(message: &M, fds: usize) -> Result<M, String> {
    let mut decoder = FrameDecoder::default();
    decoder.push(&encode(message).map_err(|error| error.to_string())?);
    let decoded = decoder.take().map_err(|error| error.to_string())?;
    let decoded = decoded.ok_or("half a frame")?;
    if usize::from(decoded.header.nfds) != fds {
        return Err(format!("a frame with {fds} descriptors promises others"));
    }
    let message = decoded.message().map_err(|error| error.to_string())?;
    message.ok_or_else(|| "a frame of an unknown kind".into())
}
