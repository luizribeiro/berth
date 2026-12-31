use roost_types::{Blake3, Millis};
use roost_vmm_proto::{
    Ack, AgentCommand, BackendError, ClientRole, CloseReason, CmdId, FromBackend, Hint,
    MAX_PENDING, Phase, StopMode, StreamId, StreamKind, Verdict, VmmCommand, VmmEvent,
};

use super::{
    AgentCall, Change, Command, CommandKey, Endpoint, EndpointOut, FdToken, MAX_REPLIES,
    MAX_STREAMS, MAX_TIMEOUT, Outs, Remembered, SessionId, Stream,
};
use crate::{In, Translate};

impl<T: Translate> Endpoint<T> {
    pub(super) fn receive(
        &mut self,
        now: Millis,
        session: SessionId,
        key: CommandKey,
        timeout: Option<Millis>,
        command: &VmmCommand,
        out: &mut Outs<T>,
    ) {
        let (_, id) = key;
        let refuse = |message: &str| Err(BackendError::refused(message));
        let Ok(json) = serde_json::to_vec(command) else {
            let result = refuse("this command has no wire form");
            return Self::acknowledge(session, id, result, out);
        };
        let fingerprint = Blake3::of(&json);
        if let Some(known) = self.commands.get_mut(&key) {
            if known.fingerprint == fingerprint {
                known.session = session;
            } else {
                Self::acknowledge(
                    session,
                    id,
                    refuse("this id belongs to another command"),
                    out,
                );
            }
            return;
        }
        if let Some(known) = self.replies.get(&key) {
            let result = match &known.result {
                _ if known.fingerprint != fingerprint => {
                    refuse("this id belongs to another command")
                }
                Ok(Ack::Stream(_)) => refuse("the stream was handed out already"),
                result => result.clone(),
            };
            return Self::acknowledge(session, id, result, out);
        }
        let timeout = timeout.unwrap_or_else(|| default_timeout(command));
        let entry = Command {
            session,
            command: command.clone(),
            fingerprint,
            deadline: now.saturating_add(timeout.min(MAX_TIMEOUT)),
            run: None,
        };
        let full = self.commands.len() >= MAX_PENDING;
        self.commands.insert(key, entry);
        if full {
            self.answer(key, Err(BackendError::exhausted("commands")), out);
        } else if let Err(error) = self.permit(key.0, command) {
            self.answer(key, Err(error), out);
        } else {
            self.admit(now, key, out);
        }
    }

    /// What does not depend on the state of the VMM.
    pub(super) fn permit(
        &self,
        role: ClientRole,
        command: &VmmCommand,
    ) -> Result<(), BackendError> {
        if let VmmCommand::SetPaused { incarnation, .. } | VmmCommand::RetryDisk { incarnation, .. } =
            command
            && *incarnation != self.runtime.incarnation
        {
            return Err(BackendError::refused("the VM has restarted"));
        }
        if !role.may(command) {
            return Err(BackendError::refused("this client may not do that"));
        }
        match command {
            VmmCommand::Unknown
            | VmmCommand::Stop(StopMode::Unknown)
            | VmmCommand::Agent(AgentCommand::Unknown)
            | VmmCommand::OpenStream {
                kind: StreamKind::Unknown | StreamKind::Vsock { .. },
                ..
            } => Err(BackendError::refused(
                "this endpoint does not know that command",
            )),
            _ => match command.needs() {
                Some(cap) if !self.caps.contains(&cap) => Err(BackendError::unsupported(cap)),
                _ => Ok(()),
            },
        }
    }

    pub(super) fn admit(&mut self, now: Millis, key: CommandKey, out: &mut Outs<T>) {
        let Some(command) = self.commands.get(&key).map(|entry| entry.command.clone()) else {
            return;
        };
        let state = self.state();
        let verdict = state.verdict(&command);
        if verdict == Verdict::Wait
            && matches!(
                command,
                VmmCommand::SetPaused { .. } | VmmCommand::RetryDisk { .. }
            )
        {
            return self.answer(key, Err(BackendError::control_lost()), out);
        }
        if let VmmCommand::RetryDisk { disk, .. } = &command
            && !matches!(
                self.disk_error(disk),
                Some(Hint::BlockIoError { no_space: true, .. })
            )
        {
            return self.answer(
                key,
                Err(BackendError::refused(
                    "the last disk failure was not out of space",
                )),
                out,
            );
        }
        if verdict != Verdict::Wait && command.is_lifecycle() {
            // Quitting must work even when another command hangs.
            let mut others = self.changing.values();
            if let Some(other) = others.find(|other| other.quits || !quits(&command)) {
                let error = BackendError::busy(other.id);
                return self.answer(key, Err(error), out);
            }
        }
        match verdict {
            Verdict::Wait => self.held.push_back(key),
            Verdict::NoChange => self.answer(key, Ok(Ack::NoChange), out),
            Verdict::Conflict { valid_in } => {
                let error = BackendError::conflict(state.class(), valid_in);
                self.answer(key, Err(error), out);
            }
            Verdict::Run => self.start(now, key, &command, out),
        }
    }

    pub(super) fn start(
        &mut self,
        now: Millis,
        key: CommandKey,
        command: &VmmCommand,
        out: &mut Outs<T>,
    ) {
        match command {
            VmmCommand::Cancel { cmd } => {
                let target = (key.0, *cmd);
                let ack = match self.commands.get(&target) {
                    Some(entry) if target != key => {
                        let error = match entry.run {
                            None => BackendError::control_lost(),
                            Some(_) => BackendError::indeterminate("cancelled"),
                        };
                        self.abandon(target, error, out);
                        Ack::Done
                    }
                    _ => Ack::NoChange,
                };
                self.answer(key, Ok(ack), out);
            }
            VmmCommand::CloseStream { stream } => {
                let session = self.commands.get(&key).map(|entry| entry.session);
                let ours = self.streams.get(stream);
                let ours = ours.filter(|stream| Some(stream.session) == session);
                let ack = match ours.map(|stream| stream.opening) {
                    None => Ack::NoChange,
                    Some(Some(opening)) => {
                        let error = BackendError::indeterminate("closed while it was opening");
                        self.abandon(opening, error, out);
                        Ack::Done
                    }
                    Some(None) => {
                        self.streams.remove(stream);
                        out.push(EndpointOut::CloseStream(*stream));
                        Ack::Done
                    }
                };
                self.answer(key, Ok(ack), out);
            }
            VmmCommand::OpenStream { stream, kind } => self.open(key, *stream, kind, out),
            VmmCommand::Agent(command) => {
                if *command == (AgentCommand::Shutdown { reboot: false }) {
                    let mode = StopMode::Acpi;
                    self.hint(Hint::HostStop { mode }, out);
                }
                let run = self.run(key);
                out.push(EndpointOut::AgentCommand(AgentCall(run), command.clone()));
            }
            VmmCommand::Probe if self.exit.is_some() => {
                let session = self.commands.get(&key).map(|entry| entry.session);
                if let (Some(session), Some(observed)) = (session, self.current()) {
                    self.notify(session, VmmEvent::Observed(observed), out);
                }
                self.answer(key, Ok(Ack::Done), out);
            }
            _ => {
                if let VmmCommand::Stop(mode) = command {
                    // Without it, nobody could tell later why the VMM ended.
                    self.hint(Hint::HostStop { mode: *mode }, out);
                }
                let run = self.run(key);
                if command.is_lifecycle() {
                    let quits = quits(command);
                    self.changing.insert(run, Change { id: key.1, quits });
                }
                // The endpoint owns the run identity and the latest pause reason.
                let native = match command {
                    VmmCommand::SetPaused { paused: true, .. } => &VmmCommand::Pause,
                    VmmCommand::SetPaused { paused: false, .. } | VmmCommand::RetryDisk { .. } => {
                        &VmmCommand::Resume
                    }
                    other => other,
                };
                self.tell(now, In::Cmd(CmdId(run), native));
            }
        }
    }

    pub(super) fn run(&mut self, key: CommandKey) -> u64 {
        self.next_run += 1;
        self.running.insert(self.next_run, key);
        if let Some(entry) = self.commands.get_mut(&key) {
            entry.run = Some(self.next_run);
        }
        self.next_run
    }

    pub(super) fn open(
        &mut self,
        key: CommandKey,
        stream: StreamId,
        kind: &StreamKind,
        out: &mut Outs<T>,
    ) {
        let Some(session) = self.commands.get(&key).map(|entry| entry.session) else {
            return;
        };
        if self.streams.contains_key(&stream) {
            let error = BackendError::refused("this stream is open already");
            return self.answer(key, Err(error), out);
        }
        if self.streams.len() >= MAX_STREAMS {
            return self.answer(key, Err(BackendError::exhausted("streams")), out);
        }
        let kind = kind.clone();
        let opening = if matches!(kind, StreamKind::Serial { .. }) {
            match self.translator.stream(&kind) {
                Ok(recipe) => EndpointOut::Dial {
                    stream,
                    kind,
                    recipe,
                },
                Err(error) => return self.answer(key, Err(error), out),
            }
        } else {
            EndpointOut::AgentStream { stream, kind }
        };
        self.run(key);
        let entry = Stream {
            session,
            opening: Some(key),
            lost_bytes: 0,
        };
        self.streams.insert(stream, entry);
        out.push(opening);
    }

    pub(super) fn opened(
        &mut self,
        stream: StreamId,
        result: Result<FdToken, BackendError>,
        out: &mut Outs<T>,
    ) {
        let opening = self
            .streams
            .get_mut(&stream)
            .and_then(|stream| stream.opening.take());
        match (opening, result) {
            (Some(key), Ok(fd)) => {
                let Some(entry) = self.forget(key) else {
                    return out.push(EndpointOut::DropFd(fd));
                };
                let result = Ok(Ack::Stream(stream));
                self.remember(key, entry.fingerprint, &result);
                out.push(EndpointOut::Frame {
                    session: entry.session,
                    frame: Box::new(FromBackend::Ack { id: key.1, result }),
                    fds: vec![fd],
                });
            }
            (Some(key), Err(error)) => {
                self.streams.remove(&stream);
                self.answer(key, Err(error), out);
            }
            // Somebody gave up on it.
            (None, Ok(fd)) => out.push(EndpointOut::DropFd(fd)),
            (None, Err(_)) => {}
        }
    }

    pub(super) fn stream_closed(
        &mut self,
        stream: StreamId,
        reason: CloseReason,
        out: &mut Outs<T>,
    ) {
        let open = self.streams.get(&stream);
        if open.is_some_and(|stream| stream.opening.is_none())
            && let Some(closed) = self.streams.remove(&stream)
        {
            let event = VmmEvent::StreamClosed { stream, reason };
            self.notify(closed.session, event, out);
        }
    }

    /// Answers a command that may still take effect.
    pub(super) fn abandon(&mut self, key: CommandKey, error: BackendError, out: &mut Outs<T>) {
        let opening = self
            .streams
            .extract_if(.., |_, stream| stream.opening == Some(key));
        out.extend(opening.map(|(id, _)| EndpointOut::CloseStream(id)));
        self.answer(key, Err(error), out);
    }

    pub(super) fn finish(
        &mut self,
        run: u64,
        result: Result<Ack, BackendError>,
        out: &mut Outs<T>,
    ) {
        if let Some(key) = self.running.get(&run).copied() {
            self.answer(key, result, out);
        }
    }

    /// Takes a command off every list, because it is answered.
    pub(super) fn forget(&mut self, key: CommandKey) -> Option<Command> {
        let entry = self.commands.remove(&key)?;
        match entry.run {
            Some(run) => drop(self.running.remove(&run)),
            None => self.held.retain(|held| *held != key),
        }
        Some(entry)
    }

    pub(super) fn answer(
        &mut self,
        key: CommandKey,
        result: Result<Ack, BackendError>,
        out: &mut Outs<T>,
    ) {
        if let Some(entry) = self.forget(key) {
            self.remember(key, entry.fingerprint, &result);
            if self.sessions.contains_key(&entry.session) {
                Self::acknowledge(entry.session, key.1, result, out);
            }
        }
    }

    pub(super) fn remember(
        &mut self,
        key: CommandKey,
        fingerprint: Blake3,
        result: &Result<Ack, BackendError>,
    ) {
        let remembered = Remembered {
            fingerprint,
            // Keeping every process table for replay would pin minutes of guest data per VM.
            result: match result {
                Ok(Ack::Processes(_)) => {
                    Err(BackendError::refused("the process sample has expired"))
                }
                other => other.clone(),
            },
        };
        self.replies.insert(key, remembered);
        self.replied.push_back(key);
        if self.replied.len() > MAX_REPLIES
            && let Some(oldest) = self.replied.pop_front()
        {
            self.replies.remove(&oldest);
        }
    }

    pub(super) fn acknowledge(
        session: SessionId,
        id: CmdId,
        result: Result<Ack, BackendError>,
        out: &mut Outs<T>,
    ) {
        Self::send(session, FromBackend::Ack { id, result }, out);
    }
}

pub(super) const fn quits(command: &VmmCommand) -> bool {
    matches!(command, VmmCommand::Stop(StopMode::Quit))
}

const fn default_timeout(command: &VmmCommand) -> Millis {
    match command.phase() {
        Phase::Bringup => Millis(60_000),
        Phase::Stop => Millis(30_000),
        Phase::Command | Phase::Stream => Millis(10_000),
    }
}
