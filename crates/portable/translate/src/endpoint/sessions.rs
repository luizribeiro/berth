use std::collections::BTreeSet;

use roost_types::Millis;
use roost_vmm_proto::{
    BackendError, ClientRole, CloseReason, EndpointHello, FromBackend, Hint, Observed, PROTO,
    PauseReason, PortEvent, RunState, ToBackend, VmmEvent,
};

use super::{Endpoint, EndpointOut, GREETING_TIMEOUT, MAX_SESSIONS, Outs, Session, SessionId};
use crate::Translate;

impl<T: Translate> Endpoint<T> {
    pub(super) fn attach(
        &mut self,
        now: Millis,
        session: SessionId,
        roles: BTreeSet<ClientRole>,
        out: &mut Outs<T>,
    ) {
        if self.sessions.len() >= MAX_SESSIONS {
            return Self::turn_away(session, CloseReason::Refused, out);
        }
        let deadline = now.saturating_add(GREETING_TIMEOUT);
        self.sessions
            .insert(session, Session::Greeting { roles, deadline });
    }

    pub(super) fn turn_away(session: SessionId, reason: CloseReason, out: &mut Outs<T>) {
        Self::send(session, FromBackend::Closing { reason }, out);
        out.push(EndpointOut::CloseSession(session));
    }

    pub(super) fn close(&mut self, session: SessionId, reason: CloseReason, out: &mut Outs<T>) {
        Self::turn_away(session, reason, out);
        self.detach(session, out);
    }

    pub(super) fn detach(&mut self, session: SessionId, out: &mut Outs<T>) {
        let controlled = self.controller() == Some(session);
        if self.sessions.remove(&session).is_none() {
            return;
        }
        if controlled && self.policy.take().is_some() {
            out.push(EndpointOut::GuestPolicy(None));
        }
        let streams = self
            .streams
            .extract_if(.., |_, stream| stream.session == session);
        out.extend(streams.map(|(id, _)| EndpointOut::CloseStream(id)));
        // What runs already runs on, and its reply waits for a client that asks again.
        let commands = &mut self.commands;
        self.held.retain(|key| {
            let gone = commands
                .get(key)
                .is_none_or(|command| command.session == session);
            if gone {
                commands.remove(key);
            }
            !gone
        });
    }

    pub(super) fn controller(&self) -> Option<SessionId> {
        let mut sessions = self.sessions.iter();
        let (id, _) = sessions.find(|(_, session)| {
            let role = ClientRole::Controller;
            matches!(session, Session::Open { role: this, .. } if *this == role)
        })?;
        Some(*id)
    }

    pub(super) fn frame(
        &mut self,
        now: Millis,
        session: SessionId,
        frame: &ToBackend,
        out: &mut Outs<T>,
    ) {
        let role = match self.sessions.get(&session) {
            None => return,
            Some(Session::Greeting { roles, .. }) => {
                let ToBackend::Hello { proto, client } = frame else {
                    let reason = CloseReason::Protocol("the first message must be a hello".into());
                    return self.close(session, reason, out);
                };
                if *proto != PROTO {
                    let reason =
                        CloseReason::Protocol(format!("this endpoint speaks version {PROTO}"));
                    return self.close(session, reason, out);
                }
                let taken = self
                    .sessions
                    .values()
                    .any(|session| matches!(session, Session::Open { role, .. } if role == client));
                if taken || !roles.contains(client) {
                    return self.close(session, CloseReason::Refused, out);
                }
                return self.greet(now, session, *client, out);
            }
            Some(Session::Open { role, .. }) => *role,
        };
        match frame {
            ToBackend::Hello { .. } => {
                let reason = CloseReason::Protocol("a second hello".into());
                self.close(session, reason, out);
            }
            ToBackend::GuestPolicy(policy) if role == ClientRole::Controller => {
                // One that names another incarnation was meant for a VMM that is gone.
                let current = policy.incarnation == self.runtime.incarnation;
                if current && self.exit.is_none() {
                    self.policy = Some(*policy);
                    out.push(EndpointOut::GuestPolicy(self.policy));
                }
            }
            ToBackend::GuestPolicy(_) => self.close(session, CloseReason::Refused, out),
            ToBackend::Cmd {
                id,
                vm,
                timeout,
                cmd,
            } => {
                if *vm == self.runtime.vm {
                    self.receive(now, session, (role, *id), *timeout, cmd, out);
                } else {
                    let error = BackendError::refused("this is the endpoint of another VM");
                    Self::acknowledge(session, *id, Err(error), out);
                }
            }
            _ => {}
        }
    }

    pub(super) fn greet(
        &mut self,
        now: Millis,
        session: SessionId,
        role: ClientRole,
        out: &mut Outs<T>,
    ) {
        self.epoch.0 += 1;
        let open = Session::Open {
            role,
            epoch: self.epoch,
            seq: 0,
            informed: false,
            synced: false,
        };
        self.sessions.insert(session, open);
        let hello = EndpointHello {
            proto: PROTO,
            endpoint: self.info.name.clone(),
            backend: self.backend.clone(),
            hosting: self.info.hosting,
            vm: self.runtime.vm,
            generation: self.runtime.generation,
            incarnation: self.runtime.incarnation,
            caps: self.caps.clone(),
        };
        Self::send(session, FromBackend::Hello(hello), out);
        self.sync(session, out);
        if role == ClientRole::Controller {
            self.report_refusals(now, out);
        }
    }

    pub(super) fn disk_error(&self, disk: &roost_types::DeviceSlot) -> Option<&Hint> {
        self.hints
            .iter()
            .rev()
            .find(|hint| matches!(hint, Hint::BlockIoError { slot, .. } if slot == disk))
    }

    /// Brings one client up to date.
    pub(super) fn sync(&mut self, session: SessionId, out: &mut Outs<T>) {
        let Some(observed) = self.current() else {
            return;
        };
        // The state names the disk that failed, and not why.
        let failed = match &observed.run {
            RunState::Paused {
                reason: PauseReason::IoError(slot),
            } => self.disk_error(slot),
            _ => None,
        };
        // Whoever was away would take the end for the guest's own.
        let is_stop = |hint: &&Hint| matches!(hint, Hint::HostStop { .. });
        let stops = self.hints.iter().rfind(is_stop);
        let hints: Vec<_> = failed.into_iter().chain(stops).cloned().collect();
        let informed = self.is_informed(session);
        self.notify(session, VmmEvent::Observed(observed), out);
        for hint in hints {
            self.notify(session, VmmEvent::Hint(hint), out);
        }
        if !informed {
            for event in self.agent.clone() {
                self.notify(session, VmmEvent::Agent(event), out);
            }
            if self.watches_ports {
                self.notify(session, VmmEvent::Ports(PortEvent::Watched), out);
            }
            if self.used_ports {
                self.notify(session, VmmEvent::Ports(PortEvent::UsedBefore), out);
            }
        }
    }

    pub(super) fn current(&self) -> Option<Observed> {
        let mut observed = self.observed.clone()?;
        observed.console_lost_bytes = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.lost_bytes > 0)
            .map(|(id, stream)| (*id, stream.lost_bytes))
            .collect();
        Some(observed)
    }

    pub(super) fn send(session: SessionId, frame: FromBackend, out: &mut Outs<T>) {
        out.push(EndpointOut::Frame {
            session,
            frame: Box::new(frame),
            fds: Vec::new(),
        });
    }

    pub(super) fn notify(&mut self, session: SessionId, event: VmmEvent, out: &mut Outs<T>) {
        let Some(Session::Open {
            epoch,
            seq,
            informed,
            synced,
            ..
        }) = self.sessions.get_mut(&session)
        else {
            return;
        };
        let welcome = match event {
            VmmEvent::Observed(_) => {
                (*informed, *synced) = (true, true);
                true
            }
            VmmEvent::State(_) | VmmEvent::Hint(_) => *synced,
            _ => *informed,
        };
        if welcome {
            *seq += 1;
            let frame = FromBackend::Event {
                vm: self.runtime.vm,
                epoch: *epoch,
                seq: *seq,
                event,
            };
            Self::send(session, frame, out);
        }
    }

    pub(super) fn open_sessions(&self) -> Vec<SessionId> {
        self.sessions.keys().copied().collect()
    }

    pub(super) fn is_informed(&self, session: SessionId) -> bool {
        let session = self.sessions.get(&session);
        matches!(session, Some(Session::Open { informed: true, .. }))
    }

    pub(super) fn broadcast(&mut self, event: &VmmEvent, out: &mut Outs<T>) {
        for session in self.open_sessions() {
            self.notify(session, event.clone(), out);
        }
    }
}
