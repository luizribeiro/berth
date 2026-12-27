use berth_types::Millis;
use berth_vmm_proto::{FromBackend, GuestRefused};

use super::{Endpoint, EndpointOut, FdToken, Outs, REFUSAL_INTERVAL};
use crate::Translate;

impl<T: Translate> Endpoint<T> {
    pub(super) fn guest_connection(&mut self, fd: FdToken, out: &mut Outs<T>) {
        let allowed = self.policy.is_some_and(|policy| policy.self_enabled);
        let Some(session) = self.controller().filter(|_| allowed) else {
            return out.push(EndpointOut::DropFd(fd));
        };
        self.next_guest += 1;
        out.push(EndpointOut::Frame {
            session,
            frame: Box::new(FromBackend::GuestRequest {
                conn: self.next_guest,
            }),
            fds: vec![fd],
        });
    }

    pub(super) fn guest_refused(&mut self, now: Millis, refused: GuestRefused, out: &mut Outs<T>) {
        let refusals = self.refusals.entry(refused.reason).or_default();
        match &mut refusals.waiting {
            Some(waiting) => waiting.count = waiting.count.saturating_add(refused.count),
            None => refusals.waiting = Some(refused),
        }
        self.report_refusals(now, out);
    }

    pub(super) fn report_refusals(&mut self, now: Millis, out: &mut Outs<T>) {
        let Some(session) = self.controller() else {
            return;
        };
        for refusals in self.refusals.values_mut() {
            if refusals.next <= now
                && let Some(refused) = refusals.waiting.take()
            {
                refusals.next = now.saturating_add(REFUSAL_INTERVAL);
                Self::send(session, FromBackend::GuestRefused(refused), out);
            }
        }
    }
}
